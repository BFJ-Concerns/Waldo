//! What the person has said the agent may use of theirs.
//!
//! Waldo puts the question through the client's app, as the `question` module
//! says, and goes by what the app answers: a yes an app gives by itself, with
//! its approvals bypassed, is the person's. A request about the live desktop
//! with no yes standing puts it there and then. An agent that needs something
//! Waldo cannot see it use names it as `needed` in a call of the `permission`
//! tool, which puts the same question.
//!
//! A client that cannot take the question leaves the agent to ask in its own
//! conversation, and to tell Waldo the answer with that tool. A request on the
//! live desktop is then refused with words that say what to do, as it is where
//! the person says no or nobody answers, so a run with nobody at it ends with
//! the desktop left alone and an agent that knows why.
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

use crate::{
    guidance,
    question::{Channel, Question, Reply},
    result::tool_failure,
    tools::ToolResult,
};

/// What the operator has said, and for how long it holds.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Answer {
    /// No yes stands. Send it when the operator takes a yes back.
    Ask,
    /// Yes, until this server process ends, which is usually when the session
    /// does. Also for a yes that does not say how long.
    Once,
    /// Yes, for every agent using Waldo on this computer, until the operator
    /// takes it back.
    Always,
}

/// What the task needs permission for, and what the operator has told you in
/// the conversation. An answer left out changes nothing; with every field left
/// out the call only reports what stands.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PermissionRequest {
    /// The operator's answer on their live desktop: looking at it, working on
    /// it and launching programs onto it, with everything open there.
    pub live_desktop: Option<Answer>,
    /// The operator's answer on their accounts: using their saved passwords,
    /// their own application profiles or logins, or signing in as them, on any
    /// desktop.
    pub accounts: Option<Answer>,
    /// What you are about to use. Where no yes stands for some of it, the
    /// operator's app puts one question to them for all of that, and `outcome`
    /// in the result says what came of it. Answers sent in the same call are
    /// recorded first.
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

/// What the person has said in this session alone.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Said {
    #[default]
    Nothing,
    Yes,
    /// No, to a question of Waldo's, which is not put again until an answer
    /// is recorded.
    No,
}

#[derive(Debug, Default)]
struct ThisSession {
    live_desktop: Said,
    accounts: Said,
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

/// What asking for permission came to.
pub(crate) enum Asked {
    Settled {
        outcome: Outcome,
        /// What of the person's answer could not be kept.
        limitations: Vec<String>,
    },
    /// The call is to be answered with this result, which has the client put
    /// the question and make the call again.
    PutByClient(Value),
}

impl Asked {
    fn settled(outcome: Outcome, limitations: Vec<String>) -> Self {
        Self::Settled {
            outcome,
            limitations,
        }
    }
}

/// A call of the `permission` tool, with what it had to record recorded.
pub(crate) struct Told {
    pub needed: Vec<Permission>,
    limitations: Vec<String>,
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
    pub(crate) async fn ask(&self, wanted: &[Permission], channel: &Channel) -> Asked {
        let mut limitations = Vec::new();
        if let Some((question, reply)) = channel.brought(wanted)
            && let Some(outcome) = self.settle(question, reply, &mut limitations)
        {
            return Asked::settled(outcome, limitations);
        }
        loop {
            let missing = self.missing(wanted);
            if missing.is_empty() {
                return Asked::settled(Outcome::Permitted, limitations);
            }
            let open = self.open(&missing);
            if open.is_empty() {
                return Asked::settled(Outcome::Declined, limitations);
            }
            let question = Question::about(&open);
            // The turn is held until the answer is recorded, so that a call
            // waiting for it goes by that answer.
            let (reply, _turn) = match channel {
                Channel::Unavailable => {
                    return Asked::settled(Outcome::AskInConversation, limitations);
                }
                Channel::Retry(form, _) => {
                    return Asked::PutByClient(question.input_required(*form));
                }
                Channel::Session(form, questions) => {
                    let turn = questions.turn().await;
                    // The answer to a question that was out meanwhile may
                    // have settled this one.
                    if self.open(&self.missing(wanted)) != open {
                        continue;
                    }
                    (questions.put(question, *form).await, turn)
                }
            };
            if let Some(outcome) = self.settle(question, reply, &mut limitations) {
                return Asked::settled(outcome, limitations);
            }
        }
    }

    /// Records the reply to a question. Returns the outcome of anything but
    /// a yes, which may leave something still to ask for.
    fn settle(
        &self,
        question: &Question,
        reply: Reply,
        limitations: &mut Vec<String>,
    ) -> Option<Outcome> {
        match reply {
            Reply::Accepted { always } => {
                for &permission in question.about {
                    let answer = if always.contains(&permission) {
                        Answer::Always
                    } else {
                        Answer::Once
                    };
                    limitations.extend(self.record(permission, answer));
                }
                None
            }
            Reply::Declined => {
                for &permission in question.about {
                    *self.this_session().said(permission) = Said::No;
                }
                Some(Outcome::Declined)
            }
            Reply::Dismissed => Some(Outcome::Dismissed),
            Reply::Unusable => Some(Outcome::AskInConversation),
        }
    }

    /// What of `wanted` no yes stands for. One that cannot be read is not
    /// taken for a yes.
    fn missing(&self, wanted: &[Permission]) -> Vec<Permission> {
        wanted
            .iter()
            .copied()
            .filter(|&permission| matches!(self.stands(permission), Ok(Answer::Ask) | Err(_)))
            .collect()
    }

    /// What of `missing` the person has not said no to.
    fn open(&self, missing: &[Permission]) -> Vec<Permission> {
        missing
            .iter()
            .copied()
            .filter(|&permission| *self.this_session().said(permission) != Said::No)
            .collect()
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

    /// Records what a call of the `permission` tool says the person has
    /// said, or returns the tool result to refuse it with.
    pub(crate) fn tell(&self, arguments: Value) -> Result<Told, Value> {
        let request: PermissionRequest =
            crate::server::decode_tool_arguments(arguments, "PermissionRequest")
                .map_err(tool_failure)?;
        let mut limitations = Vec::new();
        for (permission, answer) in [
            (Permission::LiveDesktop, request.live_desktop),
            (Permission::Accounts, request.accounts),
        ] {
            if let Some(answer) = answer {
                limitations.extend(self.record(permission, answer));
            }
        }
        let mut needed: Vec<Permission> = Vec::new();
        for permission in request.needed.into_iter().map(Permission::from) {
            if !needed.contains(&permission) {
                needed.push(permission);
            }
        }
        Ok(Told {
            needed,
            limitations,
        })
    }

    /// Serves the rest of a `permission` call that needs something.
    pub(crate) async fn ask_as_told(&self, told: Told, channel: &Channel) -> Value {
        match self.ask(&told.needed, channel).await {
            Asked::PutByClient(result) => result,
            Asked::Settled {
                outcome,
                limitations,
            } => {
                let mut told = told;
                told.limitations.extend(limitations);
                self.report(told, Some(outcome))
            }
        }
    }

    /// The `permission` tool's result: what stands now, and what came of
    /// asking where the call had anybody asked.
    pub(crate) fn report(&self, told: Told, outcome: Option<Outcome>) -> Value {
        let mut limitations = told.limitations;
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
        if let Some(outcome) = outcome {
            structured["outcome"] = json!(outcome);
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
                    Said::Yes
                } else {
                    Said::Nothing
                };
                kept.err().map(|error| {
                    format!(
                        "The operator's always could not be kept, and holds as once: {error}. Go ahead, and tell the operator that they will be asked again in later sessions."
                    )
                })
            }
        }
    }

    fn stands(&self, permission: Permission) -> io::Result<Answer> {
        if *self.this_session().said(permission) == Said::Yes {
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
    use std::{sync::Arc, time::Duration};

    use serde_json::json;
    use tokio::sync::mpsc;
    use waldo_settings::{Permission, StandingPermissions};

    use super::{Asked, Outcome, PermissionRequest, Permissions};
    use crate::{
        guidance::SKILL_FILES,
        question::{Channel, Form, Questions},
    };

    /// A call waiting to ask looks at what stands once it has the turn, so
    /// having it before the answer is recorded would put the question again.
    #[test]
    fn no_other_question_has_its_turn_until_the_answer_is_recorded() {
        let asker = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .unwrap();
        // Has a timer of its own, as the asker's thread is held up below.
        let waiter = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let nothing_given = std::env::temp_dir().join("waldo-no-permission-given");
        let permissions = Arc::new(Permissions::new(StandingPermissions::in_directory(
            nothing_given,
        )));
        let (outgoing, mut sent) = mpsc::unbounded_channel();
        let questions = Arc::new(Questions::new(outgoing));
        let asking = asker.spawn({
            let permissions = Arc::clone(&permissions);
            let channel = Channel::Session(Form::WithAlways, Arc::clone(&questions));
            async move { permissions.ask(&[Permission::Accounts], &channel).await }
        });
        let question = waiter.block_on(sent.recv()).unwrap();

        // Holds the answer up on its way to being recorded.
        let unrecorded = permissions.this_session();
        questions.answered(&question["id"], Some(json!({"action": "accept"})));
        let turn = waiter.block_on(async {
            tokio::time::timeout(Duration::from_millis(200), questions.turn()).await
        });
        assert!(turn.is_err(), "the turn was free before the answer stood");
        drop(unrecorded);

        assert!(matches!(
            waiter.block_on(asking).unwrap(),
            Asked::Settled {
                outcome: Outcome::Permitted,
                ..
            }
        ));
    }

    #[test]
    fn every_permission_example_in_the_skill_is_one_the_tool_takes() {
        for (path, text) in SKILL_FILES {
            for span in text.split('`') {
                // A fenced block's text follows its language.
                let span = span.strip_prefix("json").unwrap_or(span).trim();
                let shows_a_request = span.starts_with('{')
                    && ["\"live_desktop\"", "\"accounts\"", "\"needed\""]
                        .iter()
                        .any(|field| span.contains(field))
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
