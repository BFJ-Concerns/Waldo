use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex as StdMutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, BufWriter},
    sync::{Mutex, mpsc, oneshot, watch},
    task::JoinSet,
};
use waldo_protocol::{
    Action, ActionReceipt, ClientId, ClientMessage, DesktopId, DesktopKind, DesktopSelector,
    EndDesktopRequest, ObservationId, ProtocolError, RequestId, ServerMessage, StopRequest,
};
use waldo_settings::{Permission, StandingPermissions};
use waldo_socket::{PipelinedControllerClient, TransportError};

use crate::{
    McpError,
    jsonrpc::{
        INVALID_REQUEST, Incoming, JsonRpcMessage, METHOD_NOT_FOUND, RpcFailure, parse_message,
        rpc_error,
    },
    permission::{Asked, Outcome, Permissions, SoFar, Told},
    question::{AnsweredCalls, Channel, Made, Questions},
    resources,
    result::{
        ImagePresentation, note_cancelled, note_permission_asked, tool_failure, tool_response,
    },
    revision::{
        Era, Handshake, check_modern_request, discover, discovery_needs_metadata,
        modern_question_form, no_revision_established,
    },
    tools::{ControllerTool, Tool, ToolCall, tools},
};

/// One MCP process and its persistent connection to the session controller.
#[derive(Clone)]
pub struct McpServer {
    socket: Arc<PathBuf>,
    presentation: ImagePresentation,
    client_id: ClientId,
    controller: Arc<Mutex<Option<Connection>>>,
    next_request_id: Arc<AtomicU64>,
    /// How many Stops have been read from the client. An Act read before a
    /// Stop is withdrawn unsent if the Stop has been read at the Act's
    /// last check before waiting for space in the controller send queue.
    stops_read: Arc<AtomicU64>,
    /// How many of the Stops read have been queued on the controller
    /// connection, or have ended without needing to be. An Act is queued
    /// only once every Stop read before it has been, so it reaches the
    /// controller after them and is not stopped by them.
    stops_sent: Arc<watch::Sender<u64>>,
    /// Held while a request is queued on the controller connection, so an
    /// Stop read during an Act's wait for queue space is sent after it
    /// and cancels it at the controller if it is still pending or running.
    sending: Arc<Mutex<()>>,
    permissions: Arc<Permissions>,
    /// The calls answered with a question for the client to put.
    answered_calls: Arc<AnsweredCalls>,
    /// What became of the Acts and Stops the client cancelled, until a result
    /// carries it. A cancelled call is never answered, so nothing else tells
    /// the agent that Waldo let its desktops go, or what that left undone.
    cancelled: Arc<StdMutex<CancelledCalls>>,
}

/// A connection to the controller, and what it has shown. An observation is
/// known to the connection it was taken on alone, and a controller started
/// since numbers its own from the beginning, so a late reply from a lost
/// connection is noted with that one.
#[derive(Clone)]
struct Connection {
    client: PipelinedControllerClient,
    /// The kind of desktop each observation returned on this connection
    /// shows. An Act names no desktop, so this is how one that would work on
    /// the live desktop is known.
    observed: Arc<StdMutex<BTreeMap<ObservationId, DesktopKind>>>,
}

/// How many observations a connection's record holds, the newest. More than
/// the controller keeps, so an Act on one dropped here would be refused there
/// as stale too.
const OBSERVATIONS_KNOWN: usize = 1024;

/// Which desktop a request is about, as far as permission goes.
enum About {
    /// A private desktop, or none.
    NothingOfTheirs,
    LiveDesktop,
    /// An Act's, whose observation this server never returned: that of a
    /// cancelled Observe, say, which the controller still holds and which may
    /// be of the live desktop.
    Unknown(ObservationId),
}

/// Where a tool call stands in the order of Acts and Stops, fixed as its
/// line is read.
enum Place {
    Act(ActTurn),
    Stop(StopPlace),
    Unordered,
}

/// A Stop read and not yet queued on the controller connection. Dropping it
/// counts the Stop as sent, which lets the Acts read after it go.
struct StopPlace {
    stops_sent: Arc<watch::Sender<u64>>,
}

impl Drop for StopPlace {
    fn drop(&mut self) {
        self.stops_sent.send_modify(|sent| *sent += 1);
    }
}

/// An Act's place in line. The server sends one Act at a time in input
/// order so a later Stop can withdraw the waiting Acts before dispatch.
struct ActTurn {
    /// Resolves once the Act read before this one has finished, or at once
    /// for the first.
    previous: Option<oneshot::Receiver<()>>,
    /// Dropped when this Act has finished, which lets the next one go.
    finished: oneshot::Sender<()>,
    /// [`McpServer::stops_read`] as this Act's line was read.
    stops_read: u64,
}

impl ActTurn {
    /// Waits for the Act before this one to finish. A call cancelled while
    /// it waits returns `None` at once, and its place passes to the next Act
    /// only once the one before it has finished.
    async fn wait(self, cancel: &mut Cancellation) -> Option<ActTurnHeld> {
        let Self {
            previous,
            finished,
            stops_read,
        } = self;
        let Some(mut previous) = previous else {
            return Some(ActTurnHeld {
                _finished: finished,
                stops_read,
            });
        };
        tokio::select! {
            biased;
            () = cancel.requested() => {
                tokio::spawn(async move {
                    let _ = previous.await;
                    drop(finished);
                });
                None
            }
            _ = &mut previous => Some(ActTurnHeld { _finished: finished, stops_read }),
        }
    }
}

/// An Act's turn, held until the Act has finished.
struct ActTurnHeld {
    _finished: oneshot::Sender<()>,
    stops_read: u64,
}

/// The order of the Acts read so far, kept by the loop that reads input.
#[derive(Default)]
struct ActLine {
    /// Resolves once the last Act read has finished.
    last: Option<oneshot::Receiver<()>>,
}

impl ActLine {
    /// Places an Act read now behind every Act read before it.
    fn join(&mut self, stops_read: u64) -> ActTurn {
        let (finished, next) = oneshot::channel();
        ActTurn {
            previous: self.last.replace(next),
            finished,
            stops_read,
        }
    }
}

/// A `tools/call` still being served, by the JSON text of its request id.
struct InFlight {
    cancel: watch::Sender<bool>,
}

/// How a tool call learns that it was cancelled.
struct Cancellation(watch::Receiver<bool>);

impl Cancellation {
    /// Whether the call has been cancelled by now.
    fn is_requested(&self) -> bool {
        *self.0.borrow()
    }

    /// Resolves once the call is cancelled, and never if it is not.
    async fn requested(&mut self) {
        if self.0.wait_for(|cancelled| *cancelled).await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// What a tool call came to.
struct ToolOutcome {
    result: Value,
    /// The private desktop stood up for the call, which nothing but this
    /// result names.
    started: Option<DesktopId>,
    /// What an Act or a Stop did, for undoing or telling of it should the
    /// call be cancelled before its result is sent.
    answered: Option<Answered>,
}

impl From<Value> for ToolOutcome {
    fn from(result: Value) -> Self {
        Self {
            result,
            started: None,
            answered: None,
        }
    }
}

/// An Act or a Stop the controller has answered, whose result has not been
/// sent.
struct Answered {
    controller: PipelinedControllerClient,
    kind: CallKind,
    end: CallEnd,
    /// Keeps the next Act waiting, so that a Stop undoing this one cannot
    /// reach it.
    _turn: Option<ActTurnHeld>,
}

/// What a served task hands back, or nothing for work that answers no
/// request.
type Completion = Option<Served>;

/// A tool call's response, by the JSON text of the request id it answers.
struct Served {
    key: String,
    response: Value,
    started: Option<DesktopId>,
    answered: Option<Answered>,
}

/// How a request is answered: at once, in input order, or by a tool call
/// served alongside later input.
enum Answer {
    Now(Result<Value, RpcFailure>),
    Call(ControllerTool, Value),
    /// A `permission` call for something the person may have to be asked for.
    Ask(Told),
}

/// A call served alongside later input.
enum Work {
    Controller(ClientMessage, Place),
    Permission(Told),
}

impl McpServer {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        let defaults = waldo_settings::Settings::from_sources(None, [], None)
            .expect("empty settings sources are valid");
        let presentation = ImagePresentation::from_settings(&defaults)
            .expect("the declared image defaults are valid");
        Self::with_image_presentation(socket, presentation)
    }

    /// Uses the operator-resolved settings for MCP image presentation.
    pub fn with_image_presentation(
        socket: impl Into<PathBuf>,
        presentation: ImagePresentation,
    ) -> Self {
        let client_id = ClientId::new(format!("waldo-mcp-{}", std::process::id()))
            .expect("a prefixed process id is never blank");
        Self {
            socket: Arc::new(socket.into()),
            presentation,
            client_id,
            controller: Arc::new(Mutex::new(None)),
            next_request_id: Arc::new(AtomicU64::new(2)),
            stops_read: Arc::new(AtomicU64::new(0)),
            stops_sent: Arc::new(watch::Sender::new(0)),
            sending: Arc::new(Mutex::new(())),
            permissions: Arc::new(Permissions::new(StandingPermissions::none())),
            answered_calls: Arc::default(),
            cancelled: Arc::default(),
        }
    }

    /// Goes by the permissions the person has given for good, and keeps
    /// there those they give from now on. Without this the server has none
    /// and keeps none, so each session's agent asks.
    pub fn with_standing_permissions(mut self, standing: StandingPermissions) -> Self {
        self.permissions = Arc::new(Permissions::new(standing));
        self
    }

    /// Serves newline-delimited JSON-RPC until the client closes stdin.
    ///
    /// Everything but a tool call is answered in input order, so the
    /// `initialize` handshake advances exactly as the client sent it. Tool
    /// calls run alongside later input, so a Stop or a cancellation can
    /// overtake an Act, but Acts reach the controller one at a time in the
    /// order their lines were read, each after every Stop read before it,
    /// and a Stop withdraws every Act read before it that had not been
    /// queued on the controller connection when the Stop was read.
    /// Responses are written apart from reading, so a client
    /// that stops reading stdout still has its input, its end of input
    /// included, acted on. Once stdin closes the server answers nothing more:
    /// calls still running are dropped and the controller connection is
    /// closed, which ends any batch it was running; responses already made
    /// are then written for at most [`SHUTDOWN_DRAIN`].
    ///
    /// Under the revisions opened by `initialize` the server may send a
    /// request of its own, a question for the person, while a call waits.
    pub async fn run<R, W>(&self, reader: R, writer: W) -> Result<(), McpError>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut lines = BufReader::new(reader).lines();
        let mut writer = BufWriter::new(writer);
        let (responses, outgoing) = mpsc::unbounded_channel();
        let questions = Arc::new(Questions::new(
            responses.clone(),
            Arc::clone(&self.permissions),
            Arc::clone(&self.stops_read),
        ));
        let output = write_responses(&mut writer, outgoing);
        tokio::pin!(output);
        let mut handshake = Handshake::default();
        let mut tasks: JoinSet<Completion> = JoinSet::new();
        let mut in_flight = HashMap::new();
        let mut acts = ActLine::default();

        loop {
            tokio::select! {
                line = lines.next_line() => match line? {
                    Some(line) => {
                        if let Some(response) =
                            self.receive(&line, &mut handshake, &questions, &mut tasks, &mut in_flight, &mut acts)
                        {
                            queue(&responses, response);
                        }
                    }
                    None => break,
                },
                Some(completed) = tasks.join_next(), if !tasks.is_empty() => match completed {
                    // A call cancelled after it finished has left the
                    // in-flight table, and its response is never sent, so
                    // what it did is undone as if it had been cancelled
                    // while it ran.
                    Ok(Some(served)) => {
                        if in_flight.remove(&served.key).is_some() {
                            queue(&responses, self.with_cancelled_calls(served.response));
                        } else {
                            let server = self.clone();
                            tasks.spawn(async move {
                                server.undo_unsent(served).await;
                                None
                            });
                        }
                    }
                    Ok(None) => {}
                    Err(error) if error.is_cancelled() => {}
                    Err(error) => return Err(std::io::Error::other(error).into()),
                },
                // The writer ends only by failing while a sender is held.
                Err(error) = &mut output => return Err(error),
            }
        }

        tasks.shutdown().await;
        self.controller.lock().await.take();
        drop((responses, questions));
        match tokio::time::timeout(SHUTDOWN_DRAIN, output).await {
            Ok(written) => written,
            Err(_) => {
                eprintln!(
                    "waldo-mcp: stdin closed and stdout took no output for {SHUTDOWN_DRAIN:?}; unwritten responses were dropped"
                );
                Ok(())
            }
        }
    }

    fn receive(
        &self,
        line: &str,
        handshake: &mut Handshake,
        questions: &Arc<Questions>,
        tasks: &mut JoinSet<Completion>,
        in_flight: &mut HashMap<String, InFlight>,
        acts: &mut ActLine,
    ) -> Option<Value> {
        let JsonRpcMessage { id, method, params } = match parse_message(line) {
            Ok(Incoming::Message(message)) => message,
            Ok(Incoming::Response { id, result }) => {
                questions.answered(&id, result);
                return None;
            }
            Err(response) => return Some(response),
        };
        let Some(id) = id else {
            // A notification's params, where present, are an object in every
            // revision. One that is malformed is ignored, as notifications
            // are never answered: it cannot complete the handshake.
            if params.as_ref().is_some_and(|params| !params.is_object()) {
                return None;
            }
            match method.as_str() {
                "notifications/initialized" => handshake.confirm(),
                "notifications/cancelled" => cancel(params.as_ref(), in_flight),
                _ => {}
            }
            return None;
        };

        let era = Era::of(params.as_ref());
        let made = match era {
            Era::Modern => self.answered_calls.made(params.as_ref()),
            Era::Handshake => Made::Afresh,
        };
        let form = match era {
            Era::Modern => modern_question_form(params.as_ref()),
            Era::Handshake => handshake.question_form(),
        };
        let answer = match self.answer(era, &method, params.as_ref(), handshake, &made) {
            Answer::Now(Ok(result)) => {
                let response = json!({ "jsonrpc": "2.0", "id": id, "result": result });
                return Some(self.with_cancelled_calls(response));
            }
            Answer::Now(Err(failure)) => return Some(failure.into_response(id)),
            answer => answer,
        };
        let key = id.to_string();
        if in_flight.contains_key(&key) {
            return Some(rpc_error(
                id,
                INVALID_REQUEST,
                "this id belongs to a request that is still being served",
            ));
        }
        let channel = match (form, era) {
            (None, _) => Channel::Unavailable,
            (Some(form), Era::Modern) => Channel::Retry(form),
            (Some(form), Era::Handshake) => {
                let act = matches!(answer, Answer::Call(ControllerTool::Act, _))
                    .then(|| self.stops_read.load(Ordering::SeqCst));
                Channel::Session(form, Arc::clone(questions), act)
            }
        };
        let (stops_read, so_far) = match made {
            // An Act made again stands where it stood when it was first made,
            // so a Stop read while the person was being asked withdraws it.
            Made::Again(call)
                if matches!(answer, Answer::Call(ControllerTool::Act, _))
                    && call.stops_read != self.stops_read.load(Ordering::SeqCst) =>
            {
                let withdrawn = if call.settle_withdrawn(params.as_ref(), &self.permissions) {
                    withdrawn_before_a_yes()
                } else {
                    withdrawn_by_stop()
                };
                let result = era.complete(tool_failure(withdrawn));
                return Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
            }
            Made::Again(call) => (
                call.stops_read,
                call.settle(params.as_ref(), &self.permissions),
            ),
            // The Act it repeats may have run, or been withdrawn by a Stop.
            // Anything else is safe to serve as a new call.
            Made::Repeated if matches!(answer, Answer::Call(ControllerTool::Act, _)) => {
                let result = era.complete(tool_failure(repeated_act()));
                return Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
            }
            Made::Repeated | Made::Afresh => {
                let taken_back = match &answer {
                    Answer::Ask(told) => told.taken_back,
                    _ => self.permissions.taken_back(),
                };
                let so_far = SoFar {
                    taken_back,
                    ..SoFar::default()
                };
                (self.stops_read.load(Ordering::SeqCst), so_far)
            }
        };
        let work = match answer {
            Answer::Call(tool, arguments) => {
                let message = match self.tool_message(tool, arguments) {
                    Ok(message) => message,
                    Err(failure) => {
                        return Some(
                            json!({ "jsonrpc": "2.0", "id": id, "result": era.complete(failure) }),
                        );
                    }
                };
                // The places of Acts and Stops in the sending order are
                // fixed here, as their lines are read, not when their tasks
                // first run.
                let place = match &message {
                    ClientMessage::Act { .. } => Place::Act(acts.join(stops_read)),
                    ClientMessage::Stop { .. } => {
                        self.stops_read.fetch_add(1, Ordering::SeqCst);
                        Place::Stop(StopPlace {
                            stops_sent: Arc::clone(&self.stops_sent),
                        })
                    }
                    _ => Place::Unordered,
                };
                Work::Controller(message, place)
            }
            Answer::Ask(told) => Work::Permission(told),
            Answer::Now(_) => unreachable!("answered above"),
        };
        let server = self.clone();
        let answers = key.clone();
        let (cancel, cancelled) = watch::channel(false);
        tasks.spawn(async move {
            let mut cancelled = Cancellation(cancelled);
            let outcome = match work {
                Work::Controller(message, place) => {
                    server
                        .call_tool(message, place, era, &channel, so_far, cancelled)
                        .await?
                }
                Work::Permission(told) => tokio::select! {
                    biased;
                    () = cancelled.requested() => return None,
                    result = server.ask_as_told(told, &channel, so_far) => result.into(),
                },
            };
            let result = era.complete(outcome.result);
            Some(Served {
                key: answers,
                response: json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                started: outcome.started,
                answered: outcome.answered,
            })
        });
        in_flight.insert(key, InFlight { cancel });
        None
    }

    fn answer(
        &self,
        era: Era,
        method: &str,
        params: Option<&Value>,
        handshake: &mut Handshake,
        made: &Made,
    ) -> Answer {
        if era == Era::Modern {
            if let Err(failure) = check_modern_request(params) {
                return Answer::Now(Err(failure));
            }
        } else {
            match method {
                "initialize" => return Answer::Now(handshake.initialize(params)),
                "ping" => return Answer::Now(Ok(json!({}))),
                "server/discover" => return Answer::Now(Err(discovery_needs_metadata())),
                "tools/list"
                | "tools/call"
                | "resources/list"
                | "resources/templates/list"
                | "resources/read"
                    if !handshake.is_established() =>
                {
                    return Answer::Now(Err(no_revision_established()));
                }
                _ => {}
            }
        }
        match method {
            "server/discover" => Answer::Now(Ok(discover())),
            "tools/list" => Answer::Now(
                check_list_params(params)
                    .map(|()| era.complete(era.cacheable(json!({ "tools": tools() })))),
            ),
            "resources/list" => {
                Answer::Now(check_list_params(params).map(|()| resources::list(era)))
            }
            "resources/templates/list" => {
                Answer::Now(check_list_params(params).map(|()| resources::templates(era)))
            }
            "resources/read" => Answer::Now(resources::read(era, params)),
            "tools/call" => match ToolCall::from_params(params) {
                // What it says is taken in as its line is read, so that the
                // requests sent after it go by that.
                Ok(ToolCall {
                    tool: Tool::Permission,
                    arguments,
                }) => match self.permissions.tell(arguments, made) {
                    Ok(told) if told.wanted.is_empty() => Answer::Now(Ok(
                        era.complete(self.permissions.report(told.limitations, None, None))
                    )),
                    Ok(told) => Answer::Ask(told),
                    Err(failure) => Answer::Now(Ok(era.complete(failure))),
                },
                Ok(ToolCall {
                    tool: Tool::Controller(tool),
                    arguments,
                }) => Answer::Call(tool, arguments),
                Err(failure) => Answer::Now(Err(failure)),
            },
            _ => Answer::Now(Err(RpcFailure::new(METHOD_NOT_FOUND, "method not found"))),
        }
    }

    /// Serves the rest of a `permission` call that wants something.
    async fn ask_as_told(&self, told: Told, channel: &Channel, mut so_far: SoFar) -> Value {
        so_far.limitations.splice(0..0, told.limitations);
        match self.permissions.ask(&told.wanted, channel, so_far).await {
            Asked::PutByClient {
                question,
                form,
                so_far,
            } => {
                let stops_read = self.stops_read.load(Ordering::SeqCst);
                self.answered_calls
                    .answer_with(question, form, so_far, stops_read)
            }
            Asked::Settled {
                outcome,
                limitations,
                asked_now,
                yes_now,
            } => {
                let to_pass_on = yes_now
                    .then(|| self.permissions.to_pass_on(&told.wanted, channel))
                    .flatten();
                self.permissions
                    .report(limitations, Some((outcome, asked_now)), to_pass_on)
            }
        }
    }

    /// Undoes what a cancelled call began, and keeps for the next result what
    /// became of an Act or a Stop. `end` is the controller's answer to the
    /// call, which for an Act comes before its answer to the Stop sent here.
    async fn undo_cancelled(
        &self,
        controller: &PipelinedControllerClient,
        kind: &CallKind,
        end: impl Future<Output = CallEnd>,
        started: Option<DesktopId>,
    ) {
        match kind {
            CallKind::Act { .. } => {
                let stop = ClientMessage::Stop {
                    request_id: self.next_controller_request_id(),
                    request: StopRequest {},
                };
                let stopped = StopEnd::of(&controller.request(stop).await);
                stopped.log("stopping a cancelled act");
                let report = cancelled_act_report(end.await, stopped);
                self.cancelled().acts.push(report);
            }
            CallKind::Stop => {
                if let CallEnd::Stop(stopped) = end.await {
                    self.cancelled().stops.push(cancelled_stop_report(stopped));
                }
            }
            CallKind::Other => {}
        }
        if let Some(desktop_id) = started {
            self.end_unclaimed_desktop(desktop_id).await;
        }
    }

    /// [`McpServer::undo_cancelled`] for a call cancelled once it had finished
    /// and before its result was sent.
    async fn undo_unsent(&self, served: Served) {
        if let Some(Answered {
            controller,
            kind,
            end,
            _turn,
        }) = served.answered
        {
            let end = std::future::ready(end);
            self.undo_cancelled(&controller, &kind, end, served.started)
                .await;
        } else if let Some(desktop_id) = served.started {
            self.end_unclaimed_desktop(desktop_id).await;
        }
    }

    fn cancelled(&self) -> MutexGuard<'_, CancelledCalls> {
        self.cancelled
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// A response with what became of the Acts and Stops cancelled since the
    /// last one, where it is a tool's result and so has somewhere to carry it.
    fn with_cancelled_calls(&self, mut response: Value) -> Value {
        if response["result"]["structuredContent"].is_object() {
            let CancelledCalls { acts, stops } = std::mem::take(&mut *self.cancelled());
            for (field, reports) in [("cancelled_acts", acts), ("cancelled_stops", stops)] {
                if !reports.is_empty() {
                    note_cancelled(&mut response["result"], field, reports);
                }
            }
        }
        response
    }

    /// Serves one tool call. Under 2026-07-28, which has no session, a Query
    /// or Observe naming `private` or no desktop is its own caller and is
    /// served on a private desktop stood up for it alone; the result's
    /// `desktop_id` is how later requests name that desktop.
    ///
    /// An Act waits for every Act read before it to finish and for every
    /// Stop read before it to be queued, and is answered as withdrawn,
    /// unsent, where a Stop was read after it before it was queued, whatever
    /// has become of the controller connection meanwhile. A Stop counts as
    /// sent once it is queued, or once it ends without being.
    ///
    /// A cancelled call is answered with nothing, and undoes what it began:
    /// a cancelled Act is stopped at the controller as the `stop` tool would
    /// stop it, before the next Act takes its turn, and a desktop stood up
    /// for a cancelled call is ended. A cancelled Stop that was sent takes
    /// effect all the same. The next result tells of a cancelled Act or Stop.
    ///
    /// A request about the live desktop with no yes standing for it has the
    /// person asked first, through `channel`. A Stop read while they are
    /// being asked for an Act withdraws the Act, whether the question is out
    /// while the call waits or between two calls. `so_far` is what a call
    /// made again brought of their answer.
    async fn call_tool(
        &self,
        mut message: ClientMessage,
        place: Place,
        era: Era,
        channel: &Channel,
        so_far: SoFar,
        mut cancel: Cancellation,
    ) -> Option<ToolOutcome> {
        let (turn, mut stop) = match place {
            Place::Act(turn) => (Some(turn.wait(&mut cancel).await?), None),
            Place::Stop(stop) => (None, Some(stop)),
            Place::Unordered => (None, None),
        };
        let kind = CallKind::of(&message);
        if let Some(turn) = &turn {
            if self.withdrawn(turn) {
                return Some(tool_failure(withdrawn_by_stop()).into());
            }
            tokio::select! {
                biased;
                () = cancel.requested() => return None,
                () = self.stops_sent_reach(turn.stops_read) => {}
            }
        }

        let connected = self.controller().await;
        // A connection made afresh knows no observation, so nothing below may
        // answer for an Act that a Stop has withdrawn meanwhile.
        if turn.as_ref().is_some_and(|turn| self.withdrawn(turn)) {
            return Some(tool_failure(withdrawn_by_stop()).into());
        }
        let controller = match connected {
            Ok(controller) => controller,
            Err(error) => return Some(crate::result::transport_failure(error).into()),
        };
        // The answer a call made again brought may have been to a question it
        // no longer needs a yes for.
        let mut asked_now = so_far.asked_now;
        let mut permission_limitations = so_far.limitations.clone();
        match controller.about(&message) {
            About::NothingOfTheirs => {}
            About::Unknown(_) if self.permissions.live_desktop_is_permitted() => {}
            About::Unknown(observation_id) => {
                return Some(tool_failure(unknown_observation(observation_id)).into());
            }
            About::LiveDesktop => {
                let wanted = [Permission::LiveDesktop];
                let asked = tokio::select! {
                    biased;
                    () = cancel.requested() => return None,
                    () = self.withdrawal(turn.as_ref()) => {
                        return Some(tool_failure(withdrawn_by_stop()).into());
                    }
                    asked = self.permissions.ask(&wanted, channel, so_far) => asked,
                };
                match asked {
                    Asked::PutByClient {
                        question,
                        form,
                        so_far,
                    } => {
                        // Only an Act is withdrawn by a Stop.
                        let stops_read = turn.as_ref().map_or(0, |turn| turn.stops_read);
                        let result = self
                            .answered_calls
                            .answer_with(question, form, so_far, stops_read);
                        return Some(result.into());
                    }
                    Asked::Settled {
                        outcome: Outcome::Permitted,
                        limitations,
                        asked_now: asked,
                        ..
                    } => {
                        asked_now = asked;
                        permission_limitations = limitations;
                    }
                    Asked::Settled { outcome, .. } => {
                        let refusal = if turn.as_ref().is_some_and(|turn| self.withdrawn(turn)) {
                            withdrawn_by_stop()
                        } else {
                            self.permissions.live_desktop_refusal(outcome)
                        };
                        return Some(tool_failure(refusal).into());
                    }
                }
            }
        }
        let started = match era {
            Era::Modern => match self
                .name_a_new_private_desktop(&controller.client, &mut message)
                .await
            {
                Ok(started) => started,
                Err(failure) => return Some(failure.into()),
            },
            Era::Handshake => None,
        };
        let pending = {
            let sending = self.sending.lock().await;
            // A call cancelled before it is queued is withdrawn unsent: an
            // Act once queued is run by the controller before it reads a
            // Stop sent after it.
            if cancel.is_requested() {
                drop(sending);
                if let Some(desktop_id) = started {
                    self.end_unclaimed_desktop(desktop_id).await;
                }
                return None;
            }
            if turn.as_ref().is_some_and(|turn| self.withdrawn(turn)) {
                return Some(tool_failure(withdrawn_by_stop()).into());
            }
            let pending = controller.client.send(message).await;
            stop.take();
            pending
        };
        let presentation = self.presentation;
        let mut answer = Box::pin(pending.response());
        let response = tokio::select! {
            biased;
            () = cancel.requested() => {
                let end = async { CallEnd::of(&kind, &answer.await) };
                self.undo_cancelled(&controller.client, &kind, end, started).await;
                return None;
            }
            response = &mut answer => response,
        };
        let response = match started {
            Some(_) => response.map(told_to_ask_again),
            None => response,
        };
        let end = CallEnd::of(&kind, &response);
        let seen = response.as_ref().ok().and_then(|it| controller.seen(it));
        let failed = matches!(response, Ok(ServerMessage::Error { .. }) | Err(_));
        let rendered = async {
            match response {
                // Encoding a picture takes long enough to hold up a Stop
                // read meanwhile, were it done on the runtime's own threads.
                Ok(response) => {
                    tokio::task::spawn_blocking(move || tool_response(response, presentation))
                        .await
                        .expect("rendering a tool result does not panic")
                }
                Err(error) => crate::result::transport_failure(error),
            }
        };
        let mut result = tokio::select! {
            biased;
            () = cancel.requested() => {
                let end = std::future::ready(end);
                self.undo_cancelled(&controller.client, &kind, end, started).await;
                return None;
            }
            result = rendered => result,
        };
        // Only now, since a call cancelled while its picture is encoded
        // returns no observation.
        if let Some((id, kind)) = seen {
            controller.note(id, kind);
        }
        // A desktop stood up for a request that failed is one nobody was
        // told of, so nothing would ever name it again.
        let started = match started {
            Some(desktop_id) if failed => {
                self.end_unclaimed_desktop(desktop_id).await;
                None
            }
            started => started,
        };
        if asked_now || !permission_limitations.is_empty() {
            let to_pass_on = asked_now
                .then(|| {
                    self.permissions
                        .to_pass_on(&[Permission::LiveDesktop], channel)
                })
                .flatten();
            note_permission_asked(&mut result, &permission_limitations, to_pass_on);
        }
        Some(ToolOutcome {
            result,
            started,
            answered: Some(Answered {
                controller: controller.client,
                kind,
                end,
                _turn: turn,
            }),
        })
    }

    /// The controller request a tool call makes, or the tool result to
    /// answer with when its arguments do not decode.
    fn tool_message(&self, tool: ControllerTool, arguments: Value) -> Result<ClientMessage, Value> {
        let request_id = self.next_controller_request_id();
        Ok(match tool {
            ControllerTool::Observe => ClientMessage::Observe {
                request_id,
                request: decode_tool_arguments(arguments, "ObserveRequest")
                    .map_err(tool_failure)?,
            },
            ControllerTool::Act => ClientMessage::Act {
                request_id,
                request: decode_tool_arguments(arguments, "ActRequest").map_err(tool_failure)?,
            },
            ControllerTool::Query => ClientMessage::Query {
                request_id,
                request: decode_tool_arguments(arguments, "QueryRequest").map_err(tool_failure)?,
            },
            ControllerTool::Stop => ClientMessage::Stop {
                request_id,
                request: decode_tool_arguments(arguments, "StopRequest").map_err(tool_failure)?,
            },
        })
    }

    /// Where a Query or Observe names `private` or no desktop, stands a new
    /// private desktop up and names it instead. Returns the desktop stood
    /// up, or the tool result to answer with when none could be.
    async fn name_a_new_private_desktop(
        &self,
        controller: &PipelinedControllerClient,
        message: &mut ClientMessage,
    ) -> Result<Option<DesktopId>, Value> {
        let selector = match message {
            ClientMessage::Query { request, .. } => &mut request.desktop,
            ClientMessage::Observe { request, .. } => &mut request.desktop,
            _ => return Ok(None),
        };
        if !matches!(selector, None | Some(DesktopSelector::Private {})) {
            return Ok(None);
        }
        let start = ClientMessage::StartDesktop {
            request_id: self.next_controller_request_id(),
        };
        match controller.request(start).await {
            Ok(ServerMessage::DesktopStarted { result, .. }) => {
                *selector = Some(DesktopSelector::Existing {
                    desktop_id: result.desktop_id,
                });
                Ok(Some(result.desktop_id))
            }
            Ok(ServerMessage::Error { error, .. }) => Err(tool_failure(error)),
            Ok(other) => Err(tool_failure(ProtocolError::internal(format!(
                "the controller answered a private desktop's start with {other:?}"
            )))),
            Err(error) => Err(crate::result::transport_failure(error)),
        }
    }

    /// Ends a private desktop stood up for a request whose result will not
    /// name it, and reports on standard error what is known of the end where
    /// it is not a clean one. A desktop this cannot end is left to the
    /// controller's idle timeout.
    async fn end_unclaimed_desktop(&self, desktop_id: DesktopId) {
        let end = ClientMessage::EndDesktop {
            request_id: self.next_controller_request_id(),
            request: EndDesktopRequest { desktop_id },
        };
        let ended = match self.controller().await {
            Ok(controller) => controller.client.request(end).await,
            Err(error) => Err(error),
        };
        if let Some(report) = unclaimed_desktop_end_report(desktop_id, ended) {
            eprintln!("waldo-mcp: {report}");
        }
    }

    /// Whether a Stop read after this Act's line has been read since.
    fn withdrawn(&self, turn: &ActTurnHeld) -> bool {
        turn.stops_read != self.stops_read.load(Ordering::SeqCst)
    }

    /// Resolves once a Stop read after this Act has been queued or has
    /// ended, and never for a request that is no Act.
    async fn withdrawal(&self, turn: Option<&ActTurnHeld>) {
        match turn {
            Some(turn) => self.stops_sent_reach(turn.stops_read + 1).await,
            None => std::future::pending().await,
        }
    }

    /// Resolves once `stops` Stops have been queued or have ended.
    async fn stops_sent_reach(&self, stops: u64) {
        let mut sent = self.stops_sent.subscribe();
        let _ = sent.wait_for(|sent| *sent >= stops).await;
    }

    /// The controller connection, made afresh where there is none or the
    /// one there is has failed. Only a failed connection is replaced, so a
    /// call that fails late on an old connection cannot drop a newer one.
    async fn controller(&self) -> Result<Connection, TransportError> {
        let mut controller = self.controller.lock().await;
        if controller
            .as_ref()
            .is_none_or(|connection| connection.client.has_failed())
        {
            // Drop the failed connection before awaiting the replacement.
            *controller = None;
            *controller = Some(Connection {
                client: PipelinedControllerClient::connect(
                    Path::new(self.socket.as_ref()),
                    self.client_id.clone(),
                )
                .await?,
                observed: Arc::default(),
            });
        }
        Ok(controller
            .as_ref()
            .expect("controller was connected")
            .clone())
    }

    fn next_controller_request_id(&self) -> RequestId {
        RequestId::new(self.next_request_id.fetch_add(1, Ordering::Relaxed))
    }
}

impl Connection {
    /// Which desktop a request would look at or work on. A Stop only ends
    /// what this server is doing, so it never needs permission.
    fn about(&self, message: &ClientMessage) -> About {
        let selector = match message {
            ClientMessage::Query { request, .. } => request.desktop,
            ClientMessage::Observe { request, .. } => request.desktop,
            ClientMessage::Act { request, .. } => {
                return match self.observed().get(&request.observation_id) {
                    Some(DesktopKind::Live) => About::LiveDesktop,
                    Some(DesktopKind::Private) => About::NothingOfTheirs,
                    None => About::Unknown(request.observation_id),
                };
            }
            _ => return About::NothingOfTheirs,
        };
        match selector {
            Some(DesktopSelector::Live {}) => About::LiveDesktop,
            Some(DesktopSelector::Existing { desktop_id }) if self.client.is_live(desktop_id) => {
                About::LiveDesktop
            }
            _ => About::NothingOfTheirs,
        }
    }

    /// The observation a response carries, and the kind of desktop it shows.
    fn seen(&self, response: &ServerMessage) -> Option<(ObservationId, DesktopKind)> {
        let observation = match response {
            ServerMessage::Observed { observation, .. } => observation,
            ServerMessage::Acted { result, .. } => result.observation.as_ref()?,
            _ => return None,
        };
        let kind = if self.client.is_live(observation.desktop_id) {
            DesktopKind::Live
        } else {
            DesktopKind::Private
        };
        Some((observation.id, kind))
    }

    fn note(&self, observation: ObservationId, kind: DesktopKind) {
        let mut observed = self.observed();
        observed.insert(observation, kind);
        if observed.len() > OBSERVATIONS_KNOWN {
            observed.pop_first();
        }
    }

    fn observed(&self) -> MutexGuard<'_, BTreeMap<ObservationId, DesktopKind>> {
        self.observed.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Honours `notifications/cancelled` for a call still being served: the
/// call is told, and its response is never sent. A cancellation naming no
/// such call is ignored, as the protocol directs.
fn cancel(params: Option<&Value>, in_flight: &mut HashMap<String, InFlight>) {
    let Some(request_id) = params.and_then(|params| params.get("requestId")) else {
        return;
    };
    if !(request_id.is_string() || request_id.is_i64() || request_id.is_u64()) {
        return;
    }
    if let Some(cancelled) = in_flight.remove(&request_id.to_string()) {
        // A call that has finished has no receiver left to tell.
        let _ = cancelled.cancel.send(true);
    }
}

/// What the next result is to say of cancelled calls.
#[derive(Default)]
struct CancelledCalls {
    acts: Vec<Value>,
    stops: Vec<Value>,
}

/// What a cancelled call may have done that has to be undone or told of.
enum CallKind {
    Act {
        /// The places in the batch of its clipboard reads.
        clipboard_reads: Vec<usize>,
    },
    Stop,
    Other,
}

impl CallKind {
    fn of(message: &ClientMessage) -> Self {
        match message {
            ClientMessage::Act { request, .. } => Self::Act {
                clipboard_reads: request
                    .actions
                    .iter()
                    .enumerate()
                    .filter(|(_, action)| matches!(action, Action::ClipboardRead { .. }))
                    .map(|(index, _)| index)
                    .collect(),
            },
            ClientMessage::Stop { .. } => Self::Stop,
            _ => Self::Other,
        }
    }
}

/// What the controller's answer to a call says that must not be lost with
/// the call's result.
enum CallEnd {
    Ran {
        /// How far the batch got, without what it read of the clipboard: a
        /// person who interrupts an Act may be taking back the yes it was
        /// read on.
        receipts: Vec<ActionReceipt>,
        /// What no receipt says, as that its desktop ended under it.
        completion_error: Option<ProtocolError>,
        /// Told once, and so to nobody else.
        previous_lease_limitation: Option<String>,
    },
    Refused(ProtocolError),
    Unknown,
    Stop(StopEnd),
}

impl CallEnd {
    fn of(kind: &CallKind, answer: &Result<ServerMessage, TransportError>) -> Self {
        match (kind, answer) {
            (CallKind::Stop, answer) => {
                let stopped = StopEnd::of(answer);
                stopped.log("a stop");
                Self::Stop(stopped)
            }
            (CallKind::Act { clipboard_reads }, Ok(ServerMessage::Acted { result, .. })) => {
                Self::Ran {
                    receipts: result
                        .receipts
                        .iter()
                        .map(|receipt| {
                            if clipboard_reads.contains(&receipt.index) {
                                without_what_was_read(receipt)
                            } else {
                                receipt.clone()
                            }
                        })
                        .collect(),
                    completion_error: result.completion_error.clone(),
                    previous_lease_limitation: result.previous_lease_limitation.clone(),
                }
            }
            (_, Ok(ServerMessage::Error { error, .. })) => Self::Refused(error.clone()),
            _ => Self::Unknown,
        }
    }
}

/// A clipboard read's receipt with nothing the clipboard told it. A read that
/// failed can name in its error the types the clipboard offers.
fn without_what_was_read(receipt: &ActionReceipt) -> ActionReceipt {
    ActionReceipt {
        index: receipt.index,
        status: receipt.status,
        route: receipt.route,
        error: receipt.error.as_ref().map(|error| ProtocolError {
            code: error.code,
            message: "the clipboard read did not complete; what it met there is left out, since its act was cancelled".into(),
            retryable: error.retryable,
        }),
        predicate_result: receipt.predicate_result,
        output: None,
    }
}

/// What a Stop came to.
enum StopEnd {
    Stopped { cleanup_limitation: Option<String> },
    Unconfirmed(String),
}

impl StopEnd {
    fn of(answer: &Result<ServerMessage, TransportError>) -> Self {
        match answer {
            Ok(ServerMessage::Stopped { result, .. }) => Self::Stopped {
                cleanup_limitation: result.cleanup_limitation.clone(),
            },
            Ok(ServerMessage::Error { error, .. }) => Self::Unconfirmed(error.message.clone()),
            Ok(other) => Self::Unconfirmed(format!("the controller answered with {other:?}")),
            Err(error) => Self::Unconfirmed(error.to_string()),
        }
    }

    /// Reports on standard error what is not a clean end, since the session
    /// can close before any result carries it.
    fn log(&self, doing: &str) {
        match self {
            Self::Stopped {
                cleanup_limitation: None,
            } => {}
            Self::Stopped {
                cleanup_limitation: Some(limitation),
            } => eprintln!("waldo-mcp: {doing} left something unrestored: {limitation}"),
            Self::Unconfirmed(reason) => {
                eprintln!("waldo-mcp: {doing} was not confirmed: {reason}");
            }
        }
    }
}

/// What the next result says of an Act the client cancelled before its result
/// was sent. `stop` is what the Stop sent after it came to.
fn cancelled_act_report(act: CallEnd, stop: StopEnd) -> Value {
    let released = match &stop {
        StopEnd::Stopped { .. } => {
            "Waldo stopped it and let go of every desktop this server was driving."
        }
        StopEnd::Unconfirmed(_) => "Waldo could not confirm that it stopped.",
    };
    let ran = match &act {
        CallEnd::Ran { .. } => {
            "Its receipts say how far it got, and leave out anything it read from the clipboard."
        }
        CallEnd::Refused(_) => "`error` is what the controller answered it with.",
        CallEnd::Unknown | CallEnd::Stop(_) => "How far it got is not known.",
    };
    let mut report = json!({
        "message": format!(
            "An act sent earlier was cancelled before it was answered, as when the user interrupts you. {released} {ran} Observe before you send any of it again."
        ),
    });
    match act {
        CallEnd::Ran {
            receipts,
            completion_error,
            previous_lease_limitation,
        } => {
            report["receipts"] = json!(receipts);
            if let Some(error) = completion_error {
                report["completion_error"] = json!(error);
            }
            if let Some(limitation) = previous_lease_limitation {
                report["previous_lease_limitation"] = json!(limitation);
            }
        }
        CallEnd::Refused(error) => report["error"] = json!(error),
        CallEnd::Unknown | CallEnd::Stop(_) => {}
    }
    note_unrestored(&mut report, stop);
    report
}

/// What the next result says of a Stop the client cancelled before its result
/// was sent.
fn cancelled_stop_report(stop: StopEnd) -> Value {
    let came_to = match &stop {
        StopEnd::Stopped { .. } => {
            "It took effect all the same: Waldo let go of every desktop this server was driving."
        }
        StopEnd::Unconfirmed(_) => "Waldo could not confirm that it took effect.",
    };
    let mut report = json!({
        "message": format!("A stop sent earlier was cancelled before it was answered. {came_to}"),
    });
    note_unrestored(&mut report, stop);
    report
}

fn note_unrestored(report: &mut Value, stop: StopEnd) {
    if let StopEnd::Stopped {
        cleanup_limitation: Some(limitation),
    } = stop
    {
        report["cleanup_limitation"] = json!(limitation);
    }
}

/// The controller's answer to a request naming the desktop this server had
/// just stood up for it, as the agent that asked for `private` is to read it.
/// The controller calls a desktop that ended over for good, since it was
/// named; the agent named none, and asking again gives it another.
fn told_to_ask_again(mut answer: ServerMessage) -> ServerMessage {
    if let ServerMessage::Error { error, .. } = &mut answer
        && error.code == waldo_protocol::ErrorCode::UnknownDesktop
    {
        error.retryable = true;
    }
    answer
}

/// What standard error is told of the end of a private desktop nobody was
/// told of, or nothing when it ended with nothing left running.
fn unclaimed_desktop_end_report(
    desktop_id: DesktopId,
    ended: Result<ServerMessage, TransportError>,
) -> Option<String> {
    let desktop = &desktop_id;
    match ended {
        Ok(ServerMessage::DesktopEnded { result, .. }) => {
            result.cleanup_limitation.map(|limitation| {
                format!("private desktop {desktop} was ended, but not wholly: {limitation}")
            })
        }
        Ok(ServerMessage::Error { error, .. })
            if error.code == waldo_protocol::ErrorCode::UnknownDesktop =>
        {
            None
        }
        Ok(ServerMessage::Error { error, .. }) => Some(format!(
            "private desktop {desktop} was left running: {}",
            error.message
        )),
        Ok(other) => Some(format!(
            "private desktop {desktop} may still be running: the controller answered its end with {other:?}"
        )),
        Err(error) => Some(format!(
            "private desktop {desktop} may still be running: its end was not confirmed: {error}"
        )),
    }
}

/// The answer to an Act a Stop withdrew before it was queued on the
/// controller connection.
fn withdrawn_by_stop() -> ProtocolError {
    ProtocolError {
        code: waldo_protocol::ErrorCode::Cancelled,
        message: "a stop sent after this act withdrew it before it reached the desktop; none of its actions ran".into(),
        retryable: false,
    }
}

/// The answer to a withdrawn Act that brings a yes the person gave to its
/// question after the Stop.
fn withdrawn_before_a_yes() -> ProtocolError {
    let withdrawn = withdrawn_by_stop();
    ProtocolError {
        message: format!(
            "{}. The user's yes to Waldo's question came after the stop and was not kept, so they are asked again before anything uses their live desktop",
            withdrawn.message
        ),
        ..withdrawn
    }
}

/// The answer to an Act that brings the reply to a question no longer out.
fn repeated_act() -> ProtocolError {
    ProtocolError {
        code: waldo_protocol::ErrorCode::Cancelled,
        message: "Waldo has already taken the user's answer that came with this act, or is no longer waiting for it, as after a restart. None of the actions in this copy ran, but an earlier copy of the act may have run: go by that copy's result or, without one, observe the desktop before you decide whether anything is still to be sent".into(),
        retryable: false,
    }
}

/// The answer to an Act on an observation this server never returned, where
/// no yes stands for the live desktop. The person is not asked, because the
/// observation may as well be of a private desktop that has gone, and an
/// Observe settles which it is.
fn unknown_observation(observation_id: ObservationId) -> ProtocolError {
    ProtocolError {
        code: waldo_protocol::ErrorCode::StaleObservation,
        message: format!(
            "observation {} is not one this connection returned, so Waldo cannot tell which desktop it shows; none of the actions ran. Observe the desktop again and cite the new observation",
            observation_id.get()
        ),
        retryable: true,
    }
}

pub(crate) fn decode_tool_arguments<T: serde::de::DeserializeOwned>(
    value: Value,
    schema: &str,
) -> Result<T, waldo_protocol::ProtocolError> {
    serde_json::from_value(value).map_err(|error| waldo_protocol::ProtocolError {
        code: waldo_protocol::ErrorCode::InvalidRequest,
        message: format!(
            "tool arguments do not match the {schema} schema: {}",
            waldo_protocol::decode_error_detail(&error)
        ),
        retryable: false,
    })
}

/// Checks a listing's parameters. Every listing is served whole in one
/// page, so the server never issues a cursor and none it is sent is valid.
fn check_list_params(params: Option<&Value>) -> Result<(), RpcFailure> {
    match params {
        None => Ok(()),
        Some(Value::Object(params)) if params.contains_key("cursor") => Err(
            RpcFailure::invalid_params("every listing is served whole, so no cursor is valid"),
        ),
        Some(Value::Object(_)) => Ok(()),
        Some(_) => Err(RpcFailure::invalid_params("params must be an object")),
    }
}

/// How long responses made before stdin closed may take to reach a client
/// that has stopped reading, before the server exits without them.
const SHUTDOWN_DRAIN: Duration = Duration::from_secs(2);

/// Hands a response to the writer. The writer outlives every sender, so a
/// response is lost here only once the writer has failed, which the run
/// loop reports.
fn queue(responses: &mpsc::UnboundedSender<Value>, response: Value) {
    let _ = responses.send(response);
}

/// Writes each response as one line, in the order they were queued, until
/// every sender is gone.
async fn write_responses<W>(
    writer: &mut BufWriter<W>,
    mut responses: mpsc::UnboundedReceiver<Value>,
) -> Result<(), McpError>
where
    W: AsyncWrite + Unpin,
{
    while let Some(response) = responses.recv().await {
        writer.write_all(&serde_json::to_vec(&response)?).await?;
        writer.write_all(b"\n").await?;
        writer.flush().await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use waldo_protocol::{DesktopId, EndDesktopResult, ProtocolError, RequestId, ServerMessage};
    use waldo_socket::TransportError;

    use super::{
        CallEnd, CallKind, McpServer, StopEnd, cancelled_act_report, unclaimed_desktop_end_report,
    };

    /// A desktop can end after a batch's last action, as its closing
    /// observation is taken: every receipt then stands, and only the
    /// completion error says that the desktop has gone.
    #[test]
    fn a_cancelled_act_is_told_that_its_desktop_ended() {
        let ended = json!({
            "code": "unknown_desktop",
            "message": "private desktop rampant-badger has ended",
            "retryable": false
        });
        let answer = |completion_error: Value| {
            Ok(serde_json::from_value(json!({
                "type": "acted",
                "request_id": 3,
                "result": {
                    "driving_session": 1,
                    "receipts": [],
                    "first_not_executed": null,
                    "stop_reason": "cancelled",
                    "completion_error": completion_error,
                    "verification": [],
                    "application_outcome": "inconclusive",
                    "completion_evidence": {
                        "frame_state": "unchanged",
                        "settle_deadline_reached": false,
                        "verification_agreement": "not_evaluated"
                    }
                }
            }))
            .unwrap())
        };
        let act = CallKind::Act {
            clipboard_reads: Vec::new(),
        };
        let report = |answer| {
            cancelled_act_report(
                CallEnd::of(&act, &answer),
                StopEnd::Stopped {
                    cleanup_limitation: None,
                },
            )
        };
        assert_eq!(report(answer(ended.clone()))["completion_error"], ended);
        assert!(
            report(answer(Value::Null))
                .get("completion_error")
                .is_none()
        );
    }

    #[test]
    fn an_unclaimed_desktop_end_is_reported_as_far_as_it_is_known() {
        let desktop_id = DesktopId::from_index(7).unwrap();
        let ended = |cleanup_limitation: Option<&str>| {
            Ok(ServerMessage::DesktopEnded {
                request_id: RequestId::new(2),
                result: EndDesktopResult {
                    desktop_id,
                    cleanup_limitation: cleanup_limitation.map(str::to_owned),
                },
            })
        };
        assert_eq!(unclaimed_desktop_end_report(desktop_id, ended(None)), None);

        let partly =
            unclaimed_desktop_end_report(desktop_id, ended(Some("a process ignored SIGTERM")))
                .unwrap();
        assert!(
            partly.contains("not wholly: a process ignored SIGTERM"),
            "{partly}"
        );

        let already_ended = Ok(ServerMessage::Error {
            request_id: Some(RequestId::new(2)),
            error: ProtocolError {
                code: waldo_protocol::ErrorCode::UnknownDesktop,
                message: "the controller no longer serves this desktop".into(),
                retryable: false,
            },
        });
        assert_eq!(
            unclaimed_desktop_end_report(desktop_id, already_ended),
            None
        );

        let refused = unclaimed_desktop_end_report(
            desktop_id,
            Ok(ServerMessage::Error {
                request_id: Some(RequestId::new(2)),
                error: ProtocolError::invalid_request("not yours"),
            }),
        )
        .unwrap();
        assert!(refused.contains("was left running: not yours"), "{refused}");

        let lost = unclaimed_desktop_end_report(
            desktop_id,
            Err(TransportError::OutcomeUnknown {
                reason: "connection reset".into(),
            }),
        )
        .unwrap();
        assert!(
            lost.contains("may still be running: its end was not confirmed"),
            "{lost}"
        );
        assert!(!lost.contains("left running"), "{lost}");
    }

    /// Sends each line, closes stdin, and returns every response the server
    /// wrote, in order.
    async fn exchange(lines: &[Value]) -> Vec<Value> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let (mut client_write, server_read) = tokio::io::duplex(64 * 1024);
        let (server_write, mut client_read) = tokio::io::duplex(256 * 1024);
        let server = McpServer::new("/controller-is-not-needed");
        let task = tokio::spawn(async move { server.run(server_read, server_write).await });
        for line in lines {
            client_write
                .write_all(format!("{line}\n").as_bytes())
                .await
                .unwrap();
        }
        drop(client_write);
        task.await.unwrap().unwrap();

        let mut responses = Vec::new();
        let mut reader = BufReader::new(&mut client_read).lines();
        while let Some(line) = reader.next_line().await.unwrap() {
            responses.push(serde_json::from_str(&line).unwrap());
        }
        responses
    }

    fn modern_meta() -> Value {
        json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {},
            "io.modelcontextprotocol/clientInfo": {"name": "test", "version": "1"}
        })
    }

    fn initialize(id: u64) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "test", "version": "1"}
        }})
    }

    fn initialized() -> Value {
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
    }

    #[tokio::test]
    async fn stdio_negotiates_and_lists_tools_without_a_controller() {
        let responses = exchange(&[
            initialize(1),
            initialized(),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        ])
        .await;
        let [initialized, listed] = responses.as_slice() else {
            panic!("{responses:?}");
        };

        assert_eq!(initialized["result"]["protocolVersion"], "2025-06-18");
        let instructions = initialized["result"]["instructions"].as_str().unwrap();
        assert!(instructions.contains("load the desktop-control skill"));
        assert_eq!(listed["result"]["tools"].as_array().unwrap().len(), 5);
        assert!(listed["result"].get("resultType").is_none());
    }

    #[tokio::test]
    async fn a_modern_client_discovers_lists_and_calls_without_a_handshake() {
        let responses = exchange(&[
            json!({"jsonrpc": "2.0", "id": "d", "method": "server/discover", "params": {"_meta": modern_meta()}}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {"_meta": modern_meta()}}),
            json!({"jsonrpc": "2.0", "id": 3, "method": "ping", "params": {"_meta": modern_meta()}}),
        ])
        .await;
        let [discovered, listed, pinged] = responses.as_slice() else {
            panic!("{responses:?}");
        };

        assert_eq!(discovered["id"], "d");
        assert_eq!(
            discovered["result"]["supportedVersions"],
            json!(["2026-07-28"])
        );
        let instructions = discovered["result"]["instructions"].as_str().unwrap();
        assert!(instructions.contains("load the desktop-control skill"));
        assert_eq!(listed["result"]["resultType"], "complete");
        assert_eq!(listed["result"]["cacheScope"], "public");
        assert!(listed["result"]["ttlMs"].as_u64().is_some());
        assert_eq!(
            listed["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
            "waldo"
        );
        assert_eq!(listed["result"]["tools"].as_array().unwrap().len(), 5);
        // 2026-07-28 has no ping.
        assert_eq!(pinged["error"]["code"], -32601);
    }

    #[tokio::test]
    async fn a_modern_request_must_carry_a_spoken_version_and_capabilities() {
        let mut no_capabilities = modern_meta();
        no_capabilities
            .as_object_mut()
            .unwrap()
            .remove("io.modelcontextprotocol/clientCapabilities");
        let mut older = modern_meta();
        older["io.modelcontextprotocol/protocolVersion"] = json!("2025-11-25");
        let responses = exchange(&[
            json!({"jsonrpc": "2.0", "id": 1, "method": "server/discover", "params": {}}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "server/discover", "params": {"_meta": no_capabilities}}),
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {"_meta": older}}),
            json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"_meta": modern_meta(), "name": "click"}}),
            json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"_meta": modern_meta(), "name": "stop", "arguments": []}}),
        ])
        .await;
        let codes: Vec<_> = responses
            .iter()
            .map(|response| response["error"]["code"].as_i64().unwrap())
            .collect();

        assert_eq!(codes, [-32602, -32602, -32022, -32602, -32602]);
        assert_eq!(
            responses[2]["error"]["data"],
            json!({"supported": ["2026-07-28"], "requested": "2025-11-25"})
        );
    }

    #[tokio::test]
    async fn earlier_revisions_serve_tools_only_once_the_handshake_completes() {
        let responses = exchange(&[
            json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "stop"}}),
            json!({"jsonrpc": "2.0", "id": 10, "method": "resources/list"}),
            initialize(4),
            json!({"jsonrpc": "2.0", "id": 5, "method": "tools/list"}),
            initialized(),
            initialize(6),
            json!({"jsonrpc": "2.0", "id": 7, "method": "tools/list"}),
            json!({"jsonrpc": "2.0", "id": 8, "method": "prompts/list"}),
            json!({"jsonrpc": "2.0", "id": 9, "method": "resources/read", "params": {"uri": "skill://desktop-control/SKILL.md"}}),
        ])
        .await;
        let outcome = |id: u64| {
            let response = responses
                .iter()
                .find(|response| response["id"] == id)
                .unwrap_or_else(|| panic!("no response to {id}: {responses:?}"));
            response["error"]["code"].as_i64().unwrap_or(0)
        };

        assert_eq!(outcome(1), 0);
        assert_eq!(outcome(2), -32602);
        assert_eq!(outcome(3), -32602);
        assert_eq!(outcome(10), -32602);
        assert_eq!(outcome(4), 0);
        assert_eq!(outcome(5), -32602);
        assert_eq!(outcome(6), -32600);
        assert_eq!(outcome(7), 0);
        assert_eq!(outcome(8), -32601);
        assert_eq!(outcome(9), 0);
        assert_eq!(responses.len(), 10, "{responses:?}");
    }

    #[tokio::test]
    async fn parameters_that_are_not_structured_are_refused_not_ignored() {
        let responses = exchange(&[
            initialize(1),
            initialized(),
            json!({"jsonrpc": "2.0", "id": 2, "method": "ping", "params": true}),
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": "invalid"}),
            json!({"jsonrpc": "2.0", "id": 4, "method": "tools/list", "params": []}),
            json!({"jsonrpc": "2.0", "id": 5, "method": "tools/list", "params": {"cursor": "next"}}),
            json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": 7}),
            json!({"jsonrpc": "2.0", "id": 6, "method": "tools/list"}),
        ])
        .await;
        let codes: Vec<_> = responses[1..]
            .iter()
            .map(|response| response["error"]["code"].as_i64().unwrap_or(0))
            .collect();

        assert_eq!(codes, [-32600, -32600, -32602, -32602, 0]);
    }

    #[tokio::test]
    async fn stdio_refuses_invalid_request_envelopes_with_a_null_or_valid_id() {
        let (mut client_write, server_read) = tokio::io::duplex(16 * 1024);
        let (server_write, mut client_read) = tokio::io::duplex(16 * 1024);
        let server = McpServer::new("/controller-is-not-needed");
        let task = tokio::spawn(async move { server.run(server_read, server_write).await });

        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        client_write
            .write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":true,\"method\":\"ping\"}\n{\"jsonrpc\":\"2.0\",\"id\":{\"x\":1},\"method\":\"ping\"}\n{}\nnot json\n",
            )
            .await
            .unwrap();
        drop(client_write);

        let mut lines = BufReader::new(&mut client_read).lines();
        let mut codes = Vec::new();
        while let Some(line) = lines.next_line().await.unwrap() {
            let response: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(response["id"], Value::Null, "{response}");
            assert!(response.get("result").is_none(), "{response}");
            codes.push(response["error"]["code"].as_i64().unwrap());
        }

        assert_eq!(codes, [-32600, -32600, -32600, -32700]);
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn stdio_rejects_a_request_that_is_not_json_rpc_2() {
        let (mut client_write, server_read) = tokio::io::duplex(16 * 1024);
        let (server_write, mut client_read) = tokio::io::duplex(16 * 1024);
        let server = McpServer::new("/controller-is-not-needed");
        let task = tokio::spawn(async move { server.run(server_read, server_write).await });

        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        client_write
            .write_all(b"{\"jsonrpc\":\"1.0\",\"id\":7,\"method\":\"tools/list\"}\n")
            .await
            .unwrap();
        drop(client_write);

        let mut lines = BufReader::new(&mut client_read).lines();
        let response: Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();

        assert_eq!(response["id"], 7);
        assert_eq!(response["error"]["code"], -32600);
        assert!(response.get("result").is_none());
        task.await.unwrap().unwrap();
    }

    #[test]
    fn a_listing_takes_no_cursor_and_object_params_only() {
        assert!(super::check_list_params(None).is_ok());
        assert!(super::check_list_params(Some(&json!({"_meta": {}}))).is_ok());
        for params in [json!({"cursor": "next"}), json!("invalid"), json!([1])] {
            assert_eq!(
                super::check_list_params(Some(&params)).unwrap_err().code,
                -32602
            );
        }
    }

    #[tokio::test]
    async fn a_client_reads_the_whole_skill_over_stdio_under_either_revision() {
        let skill = include_str!("../../../plugins/waldo/skills/desktop-control/SKILL.md");
        let uri = "skill://desktop-control/SKILL.md";
        let responses = exchange(&[
            json!({"jsonrpc": "2.0", "id": 1, "method": "resources/read", "params": {"_meta": modern_meta(), "uri": uri}}),
            initialize(2),
            initialized(),
            json!({"jsonrpc": "2.0", "id": 3, "method": "resources/read", "params": {"uri": uri}}),
        ])
        .await;
        let [modern, _, handshake] = responses.as_slice() else {
            panic!("{responses:?}");
        };

        for read in [modern, handshake] {
            let contents = read["result"]["contents"].as_array().unwrap();
            assert_eq!(contents.len(), 1, "{read}");
            assert_eq!(contents[0]["uri"], uri);
            assert_eq!(contents[0]["text"].as_str().unwrap(), skill);
        }
    }

    #[tokio::test]
    async fn a_malformed_initialized_notification_leaves_the_handshake_open() {
        let responses = exchange(&[
            initialize(1),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": 7}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}}),
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"}),
        ])
        .await;
        let [_, refused, listed] = responses.as_slice() else {
            panic!("{responses:?}");
        };

        assert_eq!(refused["id"], 2);
        assert_eq!(refused["error"]["code"], -32602);
        assert_eq!(listed["id"], 3);
        assert_eq!(listed["result"]["tools"].as_array().unwrap().len(), 5);
    }
}
