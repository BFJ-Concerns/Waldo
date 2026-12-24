//! What the person has said the agent may use of theirs.
//!
//! Waldo puts the question through the client's app, as the `question` module
//! says, and goes by what the app answers: a yes an app gives by itself, with
//! its approvals bypassed, is the person's. A request about the live desktop
//! with no yes standing puts it there and then. An agent that needs something
//! Waldo cannot see it use names it as `needed` in a call of the `permission`
//! tool, which puts the same question.
//!
//! An agent may also report with that tool a yes it had in its conversation.
//! Agents read a yes into requests that hold none, and the same words one way
//! in one run and another in the next, so where the app can ask, the report is
//! no yes by itself: the app puts the question, and its answer counts. A yes
//! reported as for good is asked for as one, whatever stands already, since it
//! lets in every agent.
//!
//! A client that cannot take the question leaves the agent to ask in its own
//! conversation, and what the agent then reports is taken at its word. A
//! request on the live desktop is refused meanwhile with words that say what
//! to do, as it is where the person says no or nobody answers, so a run with
//! nobody at it ends with the desktop left alone and an agent that knows why.
//!
//! Waldo enforces the answer for the live desktop, which it serves. It cannot
//! tell an application holding the person's logins from any other, so for
//! their passwords and accounts it only remembers the answer, for the agent
//! to look up. None of this is a defence against an agent that sets out to
//! get round it.
//!
//! A yes for this once lasts as long as this process, which a client starts
//! for its agent and may keep for more than one session. One given for good is a [`StandingPermissions`]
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

use crate::{
    guidance,
    question::{Channel, Form, Made, Question, Reply},
    result::tool_failure,
    tools::ToolResult,
};

/// What the operator has said to you in the conversation, and for how long it
/// holds. Being asked to do something is no such answer.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Answer {
    /// No yes stands. Send it when the operator takes a yes back, as by
    /// telling you to stop. It counts at once.
    Ask,
    /// Yes, until this server process ends, usually when the operator quits
    /// the app you run in. Also for a yes that does not say how long.
    Once,
    /// Yes, for every agent using Waldo on this computer, until the operator
    /// takes it back.
    Always,
}

/// What the task needs permission for, and what the operator has told you in
/// the conversation about permission. Where their app can ask, a yes sent here
/// has it ask them to confirm, and counts once they do. An answer left out
/// changes nothing; with every field left out the call only reports what
/// stands.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PermissionRequest {
    /// The operator's answer on their live desktop: looking at it, working on
    /// it and launching programs onto it, with everything open there. To have
    /// them asked, name it in `needed` and leave this out.
    pub live_desktop: Option<Answer>,
    /// The operator's answer on all their accounts: using any of their saved
    /// passwords, application profiles or logins, or signing in as them, on
    /// any desktop. A yes to one they or you named is not reported.
    pub accounts: Option<Answer>,
    /// What you are about to use. Where no yes stands for some of it, the
    /// operator's app puts one question to them for all of that, and `outcome`
    /// in the result says what came of it. Answers sent in the same call are
    /// dealt with first.
    #[serde(default)]
    pub needed: Vec<Needed>,
}

/// One of the two things that are the operator's to allow, each as the field
/// of the same name describes it.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Needed {
    LiveDesktop,
    Accounts,
}

impl From<Needed> for Permission {
    fn from(needed: Needed) -> Self {
        match needed {
            Needed::LiveDesktop => Self::LiveDesktop,
            Needed::Accounts => Self::Accounts,
        }
    }
}

/// A yes a call wants to stand.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Want {
    pub permission: Permission,
    /// Whether only a yes for good will do, as for one the agent reports.
    pub for_good: bool,
}

impl Want {
    /// Any yes at all.
    pub(crate) const fn any(permission: Permission) -> Self {
        Self {
            permission,
            for_good: false,
        }
    }
}

/// What the person has said in this session alone.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Said {
    #[default]
    Nothing,
    Yes,
    /// Yes for good, which could not be kept and so holds as [`Said::Yes`]
    /// does. A call that wants a yes for good has had the person's.
    AlwaysNotKept,
    /// No, to a question of Waldo's, which is not put again until the agent
    /// reports an answer.
    No,
}

#[derive(Debug, Default)]
struct ThisSession {
    live_desktop: Said,
    accounts: Said,
    /// Whether the app failed to put the last question, though it says that it
    /// can. The agent was then told to ask in its conversation, so what it
    /// reports is taken at its word until the app gets an answer again.
    app_failed_to_ask: bool,
}

impl ThisSession {
    fn said(&mut self, permission: Permission) -> &mut Said {
        match permission {
            Permission::LiveDesktop => &mut self.live_desktop,
            Permission::Accounts => &mut self.accounts,
        }
    }
}

/// Where a call stands once the person has been asked for what it wants.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Outcome {
    /// A yes stands for all of it.
    Permitted,
    /// The person said no, now or earlier in this session.
    Declined,
    /// The question was closed without an answer.
    Dismissed,
    /// The app cannot put the question.
    AskInConversation,
}

/// What a call has of the person's answers so far.
#[derive(Debug, Default)]
pub(crate) struct SoFar {
    /// What came of a question that ended in anything but a yes.
    pub outcome: Option<Outcome>,
    /// What of the answers could not be kept.
    pub limitations: Vec<String>,
    /// Whether a question put for this call has been answered or closed.
    pub asked_now: bool,
}

/// What asking for permission came to.
pub(crate) enum Asked {
    Settled {
        outcome: Outcome,
        limitations: Vec<String>,
        /// Whether the answer came just now, and not from an earlier call.
        asked_now: bool,
    },
    /// The call is to be answered with this question, which has the client
    /// put it and make the call again.
    PutByClient {
        question: &'static Question,
        form: Form,
        limitations: Vec<String>,
        /// Whether an earlier question of this call's has been answered.
        asked_now: bool,
    },
}

/// A call of the `permission` tool, with what it had to record recorded.
pub(crate) struct Told {
    pub wanted: Vec<Want>,
    pub limitations: Vec<String>,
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

    /// Has the person asked for whatever of `wanted` no yes stands for, and
    /// says what came of it. Nobody is asked for what stands already, or
    /// again for what they have said no to in this session.
    pub(crate) async fn ask(&self, wanted: &[Want], channel: &Channel, so_far: SoFar) -> Asked {
        let SoFar {
            mut outcome,
            mut limitations,
            mut asked_now,
        } = so_far;
        loop {
            if let Some(outcome) = outcome {
                return Asked::Settled {
                    outcome,
                    limitations,
                    asked_now,
                };
            }
            let open = self.open(wanted);
            if open.is_empty() {
                outcome = Some(if wanted.iter().any(|&want| self.lacks(want)) {
                    Outcome::Declined
                } else {
                    Outcome::Permitted
                });
                continue;
            }
            let question = Question::first_of(&open);
            match channel {
                Channel::Unavailable => outcome = Some(Outcome::AskInConversation),
                Channel::Retry(form) => {
                    return Asked::PutByClient {
                        question,
                        form: *form,
                        limitations,
                        asked_now,
                    };
                }
                Channel::Session(form, questions, act) => {
                    let _turn = questions.turn().await;
                    // The answer to a question that was out meanwhile may
                    // have settled this one.
                    if self.open(wanted) != open {
                        asked_now = true;
                        continue;
                    }
                    let answered = questions.put(question, *form, *act).await;
                    outcome = answered.outcome;
                    asked_now |= answered.asked_now;
                    limitations.extend(answered.limitations);
                }
            }
        }
    }

    /// Notes whether the app has put a question and got an answer to it.
    pub(crate) fn note_app_asked(&self, asked: bool) {
        self.this_session().app_failed_to_ask = !asked;
    }

    /// Records the reply to a question. A yes has no outcome yet, since it
    /// may leave something still to ask for.
    pub(crate) fn settle(&self, question: &Question, reply: Reply) -> SoFar {
        let mut so_far = SoFar {
            asked_now: reply != Reply::Unusable,
            ..SoFar::default()
        };
        self.note_app_asked(reply != Reply::Unusable);
        match reply {
            Reply::Accepted { always } => {
                for &permission in question.about {
                    let answer = if question.for_good || always.contains(&permission) {
                        Answer::Always
                    } else {
                        Answer::Once
                    };
                    so_far.limitations.extend(self.record(permission, answer));
                }
            }
            Reply::Declined => {
                for &permission in question.about {
                    // Whoever turns down a yes for good keeps the one for
                    // this once that they have given.
                    if !question.for_good || self.lacks(Want::any(permission)) {
                        *self.this_session().said(permission) = Said::No;
                    }
                }
                so_far.outcome = Some(Outcome::Declined);
            }
            Reply::Dismissed => so_far.outcome = Some(Outcome::Dismissed),
            Reply::Unusable => so_far.outcome = Some(Outcome::AskInConversation),
        }
        so_far
    }

    /// Whether no such yes stands. One that cannot be read is not taken for a
    /// yes.
    fn lacks(&self, want: Want) -> bool {
        match self.stands(want.permission) {
            Ok(Answer::Always) => false,
            Ok(Answer::Once) => {
                want.for_good && *self.this_session().said(want.permission) != Said::AlwaysNotKept
            }
            Ok(Answer::Ask) | Err(_) => true,
        }
    }

    /// What of `wanted` is still to be asked for: no yes stands for it, and
    /// the person has not said no to it.
    fn open(&self, wanted: &[Want]) -> Vec<Want> {
        wanted
            .iter()
            .copied()
            .filter(|&want| self.lacks(want) && !self.is_declined(want.permission))
            .collect()
    }

    fn is_declined(&self, permission: Permission) -> bool {
        *self.this_session().said(permission) == Said::No
    }

    /// Whether a yes stands for the live desktop.
    pub(crate) fn live_desktop_is_permitted(&self) -> bool {
        !self.lacks(Want::any(Permission::LiveDesktop))
    }

    /// The refusal a request on the live desktop gets where asking for it
    /// came to anything but a yes.
    pub(crate) fn live_desktop_refusal(&self, outcome: Outcome) -> ProtocolError {
        let refusal = match outcome {
            Outcome::Declined => guidance::LIVE_DESKTOP_DECLINED,
            Outcome::Dismissed => guidance::LIVE_DESKTOP_DISMISSED,
            Outcome::AskInConversation | Outcome::Permitted => guidance::LIVE_DESKTOP_REFUSAL,
        };
        let message = match self.stands(Permission::LiveDesktop) {
            Ok(_) => refusal.to_owned(),
            Err(error) => format!("{refusal} {}", unreadable(&error)),
        };
        ProtocolError {
            code: ErrorCode::PermissionNeeded,
            message,
            retryable: false,
        }
    }

    /// Takes in what a call of the `permission` tool says the person has said,
    /// or returns the tool result to refuse it with. A yes is recorded at the
    /// agent's word only where the app cannot ask. Where it can, the call
    /// wants that yes from the person, and an earlier no of theirs no longer
    /// keeps the question from being put.
    ///
    /// A call made before had its answers recorded when it was first made, and
    /// the person may have changed one since. A second copy of it wants none
    /// of them either.
    pub(crate) fn tell(
        &self,
        arguments: Value,
        made: &Made,
        app_can_ask: bool,
    ) -> Result<Told, Value> {
        let request: PermissionRequest =
            crate::server::decode_tool_arguments(arguments, "PermissionRequest")
                .map_err(tool_failure)?;
        // A call made again brings the answer to a question the app did put,
        // whatever became of another since.
        let app_asks = app_can_ask
            && (matches!(made, Made::Again(_)) || !self.this_session().app_failed_to_ask);
        let afresh = matches!(made, Made::Afresh);
        let mut limitations = Vec::new();
        let mut wanted: Vec<Want> = Vec::new();
        for (permission, answer) in [
            (Permission::LiveDesktop, request.live_desktop),
            (Permission::Accounts, request.accounts),
        ] {
            let Some(answer) = answer else { continue };
            if answer == Answer::Ask || !app_asks {
                if afresh {
                    limitations.extend(self.record(permission, answer));
                }
            } else if !matches!(made, Made::Repeated) {
                if afresh {
                    let mut session = self.this_session();
                    let said = session.said(permission);
                    *said = match *said {
                        Said::No => Said::Nothing,
                        // A new report of it is confirmed like the first.
                        Said::AlwaysNotKept => Said::Yes,
                        said => said,
                    };
                }
                wanted.push(Want {
                    permission,
                    for_good: answer == Answer::Always,
                });
            }
        }
        for permission in request.needed.into_iter().map(Permission::from) {
            if wanted.iter().all(|want| want.permission != permission) {
                wanted.push(Want::any(permission));
            }
        }
        Ok(Told {
            wanted,
            limitations,
        })
    }

    /// The `permission` tool's result: what stands now, and what came of
    /// asking where the call wanted anything, with whether the person was asked
    /// just now, so that an agent does not tell them of the yes they have just
    /// given as one that stood already. `declined` stands for a no the person
    /// has given in this session, so that an agent left to ask in its
    /// conversation does not ask for that as well.
    pub(crate) fn report(
        &self,
        mut limitations: Vec<String>,
        came_of_it: Option<(Outcome, bool)>,
    ) -> Value {
        let mut stands = |permission| match self.stands(permission) {
            Ok(Answer::Ask) if self.is_declined(permission) => json!("declined"),
            Ok(answer) => json!(answer),
            Err(error) => {
                limitations.push(unreadable(&error));
                json!(Answer::Ask)
            }
        };
        let mut structured = json!({
            "type": "permission",
            "live_desktop": stands(Permission::LiveDesktop),
            "accounts": stands(Permission::Accounts),
        });
        if let Some((outcome, asked_now)) = came_of_it {
            structured["outcome"] = json!(outcome);
            structured["asked_now"] = json!(asked_now);
        }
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
                *self.this_session().said(permission) = Said::Nothing;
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
                *self.this_session().said(permission) =
                    if stands { Said::Nothing } else { Said::Yes };
                None
            }
            Answer::Always => {
                let kept = self.standing.give(permission);
                *self.this_session().said(permission) = if kept.is_err() {
                    Said::AlwaysNotKept
                } else {
                    Said::Nothing
                };
                kept.err().map(|error| {
                    format!(
                        "The operator's always could not be kept, and holds as once: {error}. Go ahead, and tell the operator that they will be asked again later."
                    )
                })
            }
        }
    }

    fn stands(&self, permission: Permission) -> io::Result<Answer> {
        if matches!(
            *self.this_session().said(permission),
            Said::Yes | Said::AlwaysNotKept
        ) {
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
        "Waldo could not read whether the operator has already said always, and takes it that they have not: {error}. Tell the operator."
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::{Value, json};
    use tokio::sync::mpsc;
    use waldo_settings::{Permission, StandingPermissions};

    use super::{PermissionRequest, Permissions, SoFar, Want};
    use crate::{
        guidance::{
            LIVE_DESKTOP_DECLINED, LIVE_DESKTOP_DISMISSED, LIVE_DESKTOP_REFUSAL, PERMISSION_TOOL,
            SKILL_FILES,
        },
        question::{AnsweredCalls, Channel, Form, Made, Question, Questions},
    };

    /// What stands for the person's accounts, as the tool reports it.
    fn accounts(permissions: &Permissions) -> Value {
        permissions.report(Vec::new(), None)["structuredContent"]["accounts"].clone()
    }

    #[tokio::test]
    async fn an_answer_stands_as_it_arrives_whatever_becomes_of_the_call() {
        for (action, stands) in [("accept", "once"), ("decline", "declined")] {
            let permissions = Arc::new(Permissions::new(StandingPermissions::none()));
            let (outgoing, mut sent) = mpsc::unbounded_channel();
            let questions = Arc::new(Questions::new(
                outgoing,
                Arc::clone(&permissions),
                Arc::default(),
            ));
            let asking = tokio::spawn({
                let permissions = Arc::clone(&permissions);
                let channel = Channel::Session(Form::WithAlways, Arc::clone(&questions), None);
                async move {
                    permissions
                        .ask(
                            &[Want::any(Permission::Accounts)],
                            &channel,
                            SoFar::default(),
                        )
                        .await
                }
            });
            let question = sent.recv().await.unwrap();

            // The call ends before it has looked at its answer: nothing else
            // runs on this thread between the two.
            questions.answered(&question["id"], Some(json!({"action": action})));
            asking.abort();
            assert!(asking.await.is_err_and(|ended| ended.is_cancelled()));

            assert_eq!(accounts(&permissions), stands);
            assert!(
                sent.try_recv().is_err(),
                "an answered question was withdrawn"
            );
        }
    }

    #[test]
    fn a_reply_counts_once_and_only_for_the_question_that_was_put() {
        let permissions = Permissions::new(StandingPermissions::none());
        let calls = AnsweredCalls::default();
        let put = || {
            calls.answer_with(
                Question::first_of(&[Want::any(Permission::Accounts)]),
                Form::WithAlways,
                vec!["an earlier limitation".into()],
                false,
                3,
            )["requestState"]
                .clone()
        };

        let other = json!({
            "requestState": put(),
            "inputResponses": {"live_desktop": {"action": "accept"}}
        });
        let Made::Again(call) = calls.made(Some(&other)) else {
            panic!("the call is out")
        };
        assert_eq!(call.stops_read, 3);
        let so_far = call.settle(Some(&other), &permissions);
        assert!(so_far.outcome.is_none());
        assert_eq!(so_far.limitations, ["an earlier limitation"]);
        assert_eq!(accounts(&permissions), "ask");

        let mut accepted = json!({
            "requestState": put(),
            "inputResponses": {"accounts": {"action": "accept"}}
        });
        let Made::Again(call) = calls.made(Some(&accepted)) else {
            panic!("the call is out")
        };
        call.settle(Some(&accepted), &permissions);
        assert_eq!(accounts(&permissions), "once");
        assert!(
            matches!(calls.made(Some(&accepted)), Made::Repeated),
            "it counted twice"
        );
        accepted.as_object_mut().unwrap().remove("requestState");
        assert!(matches!(calls.made(Some(&accepted)), Made::Afresh));

        // One a client never comes back with does not stay for good.
        let dropped = json!({"requestState": put()});
        let kept = json!({"requestState": put()});
        for _ in 0..63 {
            put();
        }
        assert!(matches!(calls.made(Some(&dropped)), Made::Repeated));
        assert!(matches!(calls.made(Some(&kept)), Made::Again(_)));
    }

    /// The JSON objects in a text the server gives a model as it stands.
    fn objects_in(text: &str) -> impl Iterator<Item = Result<Value, serde_json::Error>> {
        text.match_indices('{').map(|(start, _)| {
            serde_json::Deserializer::from_str(&text[start..])
                .into_iter()
                .next()
                .unwrap()
        })
    }

    /// A span with only one of its braces, or with a field's name wrong, is
    /// still an example an agent would copy, so any span with a brace at
    /// either end counts, wherever its lines break. A request of the
    /// controller's carries a field that no `permission` request has, and the
    /// protocol crate's tests decode those.
    #[test]
    fn every_permission_example_an_agent_is_shown_is_one_the_tool_takes() {
        let mut shown = 0;
        for (path, text) in SKILL_FILES {
            for span in text.split('`') {
                // A fenced block's text follows its language.
                let span = span.strip_prefix("json").unwrap_or(span).trim();
                if !span.starts_with('{') && !span.ends_with('}') {
                    continue;
                }
                let example: Value = serde_json::from_str(span)
                    .unwrap_or_else(|error| panic!("{path}: {error}: {span}"));
                if ["type", "source", "observation_id", "include_windows"]
                    .iter()
                    .all(|field| example.get(field).is_none())
                {
                    shown += 1;
                    if let Err(error) = serde_json::from_value::<PermissionRequest>(example) {
                        panic!("{path}: {error}: {span}");
                    }
                }
            }
        }
        assert!(shown > 0, "the skill shows no permission request");

        for text in [
            PERMISSION_TOOL,
            LIVE_DESKTOP_REFUSAL,
            LIVE_DESKTOP_DECLINED,
            LIVE_DESKTOP_DISMISSED,
        ] {
            for example in objects_in(text) {
                let example = example.unwrap_or_else(|error| panic!("{error}: {text}"));
                if let Err(error) = serde_json::from_value::<PermissionRequest>(example.clone()) {
                    panic!("{error}: {example}");
                }
            }
        }
    }
}
