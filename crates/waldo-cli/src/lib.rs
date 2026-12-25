//! Full-fidelity command-line binding for Waldo's controller protocol.

use std::{
    error::Error,
    ffi::OsString,
    fmt, fs,
    io::{self, Read},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    sync::LazyLock,
};

use base64::Engine;
use clap::{Parser, Subcommand};
use serde::de::DeserializeOwned;
use serde_json::Value;
use waldo_protocol::{
    ActRequest, Action, ClientId, ClientMessage, ConnectionId, DesktopId, DesktopSelector,
    EndDesktopRequest, ErrorCode, HandoverRequest, LaunchEnvironment, ObservationId,
    ObserveRequest, OutputId, Predicate, PrepareLaunchRequest, ProtocolError, QueryRequest,
    RequestId, ServerMessage, SourceSelector, StopRequest, decode_error_detail, published_schema,
};
use waldo_settings::StandingPermissions;
use waldo_socket::{PipelinedControllerClient, TransportError, default_socket_path};

mod permission;

use permission::{Rule, Subject};

/// The release, and the commit `install-local` built it from. A build made
/// any other way has only the release to give.
static VERSION: LazyLock<String> = LazyLock::new(|| {
    let release = env!("CARGO_PKG_VERSION");
    match option_env!("WALDO_SOURCE_REVISION") {
        Some(revision) if !revision.is_empty() => format!("{release} ({revision})"),
        _ => release.to_owned(),
    }
});

#[derive(Debug, Parser)]
#[command(
    name = "waldo",
    version = VERSION.as_str(),
    about = "Observe and control the Niri desktop and the private desktops beside it"
)]
pub struct Arguments {
    /// Override the private controller socket path.
    #[arg(long, global = true)]
    pub socket: Option<PathBuf>,

    /// The desktop a Query, Observe or Act grounding names when its document
    /// names none: `live`, `private`, or a desktop identifier Query lists.
    ///
    /// There is no default: a request naming no desktop here or in its
    /// document is refused and nothing is sent. Each invocation is a
    /// connection of its own, and `private` stands up a private desktop for
    /// that connection which stays after it closes; give that desktop's
    /// identifier to keep repeated invocations on it.
    #[arg(long, global = true, value_parser = parse_desktop)]
    pub desktop: Option<DesktopSelector>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Print the complete versioned protocol schema without contacting a controller.
    Schema,
    /// Inspect capabilities and current desktop/controller state.
    Query {
        #[arg(long)]
        include_windows: bool,
    },
    /// Capture a source described by an ObserveRequest JSON document.
    Observe {
        /// JSON document path, or '-' for standard input.
        document: PathBuf,
    },
    /// Execute an ActRequest JSON document, grounded on a fresh observation.
    ///
    /// An observation belongs to the connection that made it, so the batch is
    /// grounded on the ObserveRequest document's observation, taken on this
    /// invocation's connection. Frame predicates citing the batch's
    /// observation_id use the same fresh grounding.
    Act {
        /// JSON document path, or '-' for standard input.
        document: PathBuf,
        /// ObserveRequest document used to ground this action on the same connection.
        #[arg(long)]
        observe: PathBuf,
        /// Cancel this batch through Stop after the given delay.
        #[arg(long, conflicts_with = "handover_to")]
        stop_after_ms: Option<u64>,
        /// Transfer the acquired driving lease after this batch completes.
        #[arg(long, conflicts_with = "stop_after_ms")]
        handover_to: Option<u64>,
    },
    /// Send any non-Hello ClientMessage document as written, save that an
    /// Observe or Query naming no desktop names the one --desktop gives, and
    /// is refused when that gives none.
    Send {
        /// JSON document path, or '-' for standard input.
        document: PathBuf,
    },
    /// See or change what agents may use of yours without asking.
    ///
    /// With nothing after it, says what holds now. An agent asks before it
    /// looks at or works on your desktop, unless your own request puts the
    /// work there. A yes covers every window open there, signed in to an
    /// account or not. It asks separately before it uses a saved password or
    /// signs in to anything as you.
    Permission {
        #[arg(value_enum, requires = "rule")]
        subject: Option<Subject>,
        #[arg(value_enum)]
        rule: Option<Rule>,
    },
    /// List the private desktops, each with the connection it was stood up
    /// for and the connection driving it, if any.
    Desktops,
    /// End a private desktop with every application launched in it.
    EndDesktop {
        /// The private desktop, by the identifier `waldo desktops` lists.
        desktop_id: DesktopId,
    },
    /// Save a screenshot of one output of a desktop as a PNG file.
    ///
    /// The file is written readable by its owner alone, since a desktop's
    /// screen can show anything.
    Screenshot {
        /// The desktop, by its identifier: `waldo desktops` lists a private
        /// desktop's, and `waldo --desktop live query` reports the live
        /// desktop's.
        desktop_id: DesktopId,
        /// Where to write the PNG.
        path: PathBuf,
        /// The output to capture; by default the desktop's focused output,
        /// or its first where none is focused.
        #[arg(long)]
        output: Option<String>,
    },
    /// Run a program on a private desktop.
    ///
    /// This process becomes the program, so the process the caller started
    /// is the program itself: its identifier, exit status and output are
    /// the program's own. Nothing is printed unless the launch is refused.
    Launch {
        /// The private desktop, by the identifier Query lists it under.
        desktop_id: DesktopId,
        /// The program and its arguments, after `--`.
        #[arg(required = true, last = true)]
        command: Vec<OsString>,
    },
}

#[derive(Debug)]
pub enum CliError {
    Io(io::Error),
    Json(serde_json::Error),
    Transport(TransportError),
    HelloDocument,
    SharedStdin,
    Launch { program: OsString, error: io::Error },
    Screenshot { path: PathBuf, error: io::Error },
    NoOutput(DesktopId),
    Permission(io::Error),
    UnreadableImage(base64::DecodeError),
}

impl fmt::Display for CliError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "could not read request document: {error}"),
            Self::Json(error) => write!(formatter, "could not encode the result: {error}"),
            Self::Transport(error) => error.fmt(formatter),
            Self::HelloDocument => formatter.write_str(
                "send documents cannot contain hello; the CLI performs the authenticated handshake",
            ),
            Self::SharedStdin => formatter.write_str(
                "the action and grounding observation documents cannot both use standard input",
            ),
            Self::Launch { program, error } => {
                write!(formatter, "could not run {}: {error}", program.display())
            }
            Self::Screenshot { path, error } => {
                write!(formatter, "could not write {}: {error}", path.display())
            }
            Self::NoOutput(desktop) => {
                write!(formatter, "desktop {desktop} has no output to capture")
            }
            Self::Permission(error) => {
                write!(
                    formatter,
                    "could not read or change what agents may use: {error}"
                )
            }
            Self::UnreadableImage(error) => {
                write!(
                    formatter,
                    "the controller sent an unreadable image: {error}"
                )
            }
        }
    }
}

impl Error for CliError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) | Self::Permission(error) => Some(error),
            Self::Json(error) => Some(error),
            Self::Transport(error) => Some(error),
            Self::Launch { error, .. } | Self::Screenshot { error, .. } => Some(error),
            Self::UnreadableImage(error) => Some(error),
            Self::HelloDocument | Self::SharedStdin | Self::NoOutput(_) => None,
        }
    }
}

impl From<io::Error> for CliError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<serde_json::Error> for CliError {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value)
    }
}

impl From<TransportError> for CliError {
    fn from(value: TransportError) -> Self {
        Self::Transport(value)
    }
}

/// Executes one CLI invocation and returns its result for rendering: a JSON
/// document, or a string where the command speaks to a person in sentences.
/// [`reports_failure`] says whether that value records a failed request.
/// A launch that succeeds never returns: the process has become the
/// launched program.
pub async fn execute(arguments: Arguments) -> Result<Value, CliError> {
    if matches!(arguments.command, Command::Schema) {
        return Ok(serde_json::to_value(published_schema())?);
    }
    if let Command::Permission { subject, rule } = arguments.command {
        let standing = StandingPermissions::load()
            .map_err(|error| CliError::Permission(io::Error::other(error)))?;
        return permission::report(subject.zip(rule), &standing)
            .map(Value::String)
            .map_err(CliError::Permission);
    }

    let socket = match arguments.socket {
        Some(path) => path,
        None => default_socket_path()?,
    };
    let client_id = ClientId::new("waldo-cli").expect("the fixed CLI identity is not blank");
    let client = PipelinedControllerClient::connect(&socket, client_id).await?;
    let request_id = RequestId::new(2);
    if let Command::Act {
        document,
        observe,
        stop_after_ms,
        handover_to,
    } = arguments.command
    {
        if document == Path::new("-") && observe == Path::new("-") {
            return Err(CliError::SharedStdin);
        }
        let act_request_id = RequestId::new(3);
        let mut request: ActRequest = match request_document(&document, act_request_id)? {
            Ok(request) => request,
            Err(response) => return Ok(response),
        };
        let mut observation_request: ObserveRequest = match request_document(&observe, request_id)?
        {
            Ok(request) => request,
            Err(response) => return Ok(response),
        };
        if let Err(refusal) = name_desktop(
            &mut observation_request.desktop,
            arguments.desktop,
            request_id,
        ) {
            return Ok(refusal);
        }
        if let Err(error) = validate_replay_grounding(&mut request) {
            return Ok(serde_json::to_value(ServerMessage::Error {
                request_id: Some(act_request_id),
                error,
            })?);
        }
        let observed = client
            .request(ClientMessage::Observe {
                request_id,
                request: observation_request,
            })
            .await?;
        let ServerMessage::Observed { observation, .. } = observed else {
            return Ok(serde_json::to_value(observed)?);
        };
        for from in replay_frame_references(&mut request) {
            *from = observation.id;
        }
        request.observation_id = observation.id;
        let act_message = ClientMessage::Act {
            request_id: act_request_id,
            request,
        };
        if let Some(delay_ms) = stop_after_ms {
            let act_client = client.clone();
            let stop_client = client.clone();
            let act = async move { act_client.request(act_message).await };
            let stop = async move {
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                stop_client
                    .request(ClientMessage::Stop {
                        request_id: RequestId::new(4),
                        request: StopRequest::default(),
                    })
                    .await
            };
            let (acted, stopped) = tokio::join!(act, stop);
            return json_envelope("act_stop", acted, "stop", stopped);
        }

        let acted = client.request(act_message).await?;
        if let Some(connection) = handover_to {
            let handed_over = client
                .request(ClientMessage::Handover {
                    request_id: RequestId::new(4),
                    request: HandoverRequest {
                        target: ConnectionId::new(connection),
                        desktop: None,
                    },
                })
                .await;
            return json_envelope("act_handover", Ok(acted), "handover", handed_over);
        }
        return Ok(serde_json::to_value(acted)?);
    }
    if let Command::Launch {
        desktop_id,
        command,
    } = arguments.command
    {
        let prepared = client
            .request(ClientMessage::PrepareLaunch {
                request_id,
                request: PrepareLaunchRequest { desktop_id },
            })
            .await?;
        let ServerMessage::LaunchPrepared { result, .. } = prepared else {
            return Ok(serde_json::to_value(prepared)?);
        };
        return Err(become_program(command, &result));
    }
    let message = match arguments.command {
        Command::Schema => unreachable!("schema returned before opening the controller socket"),
        Command::Permission { .. } => {
            unreachable!("permission returned before opening the controller socket")
        }
        Command::Query { include_windows } => {
            let mut desktop = None;
            if let Err(refusal) = name_desktop(&mut desktop, arguments.desktop, request_id) {
                return Ok(refusal);
            }
            ClientMessage::Query {
                request_id,
                request: QueryRequest {
                    include_windows,
                    desktop,
                },
            }
        }
        Command::Observe { document } => {
            let mut request: ObserveRequest = match request_document(&document, request_id)? {
                Ok(request) => request,
                Err(response) => return Ok(response),
            };
            if let Err(refusal) = name_desktop(&mut request.desktop, arguments.desktop, request_id)
            {
                return Ok(refusal);
            }
            ClientMessage::Observe {
                request_id,
                request,
            }
        }
        Command::Desktops => {
            let response = client
                .request(ClientMessage::ListDesktops { request_id })
                .await?;
            if let ServerMessage::Desktops { desktops, .. } = response {
                return Ok(serde_json::json!({ "type": "desktops", "desktops": desktops }));
            }
            return Ok(serde_json::to_value(response)?);
        }
        Command::EndDesktop { desktop_id } => ClientMessage::EndDesktop {
            request_id,
            request: EndDesktopRequest { desktop_id },
        },
        Command::Screenshot {
            desktop_id,
            path,
            output,
        } => return save_screenshot(&client, desktop_id, &path, output).await,
        Command::Act { .. } => unreachable!("Act returned through its composed CLI path"),
        Command::Launch { .. } => unreachable!("Launch returned through its own CLI path"),
        Command::Send { document } => {
            let message: ClientMessage = match request_document(&document, request_id)? {
                Ok(request) => request,
                Err(response) => return Ok(response),
            };
            if matches!(message, ClientMessage::Hello { .. }) {
                return Err(CliError::HelloDocument);
            }
            match name_absent_desktop(message, arguments.desktop) {
                Ok(message) => message,
                Err(refusal) => return Ok(refusal),
            }
        }
    };

    Ok(serde_json::to_value(client.request(message).await?)?)
}

/// Reads a `--desktop` value: `live`, `private`, or a desktop identifier.
fn parse_desktop(value: &str) -> Result<DesktopSelector, String> {
    match value {
        "live" => Ok(DesktopSelector::Live {}),
        "private" => Ok(DesktopSelector::Private {}),
        identifier => identifier
            .parse()
            .map(|desktop_id| DesktopSelector::Existing { desktop_id })
            .map_err(|_| {
                format!("expected live, private or a desktop identifier, not {identifier:?}")
            }),
    }
}

/// Settles the desktop a request is about: the one its document names,
/// else the one `--desktop` gives. A request naming neither is refused with
/// the response to print, because the controller would take it as this
/// invocation's own private desktop, standing up a desktop that outlives
/// the invocation unasked; nothing is sent.
fn name_desktop(
    named: &mut Option<DesktopSelector>,
    option: Option<DesktopSelector>,
    request_id: RequestId,
) -> Result<(), Value> {
    if named.is_none() {
        *named = option;
    }
    if named.is_some() {
        return Ok(());
    }
    Err(serde_json::to_value(ServerMessage::Error {
        request_id: Some(request_id),
        error: ProtocolError::invalid_request(
            "the request names no desktop; name one in the document or with --desktop live, --desktop private or --desktop DESKTOP_ID",
        ),
    })
    .expect("a protocol error encodes as JSON"))
}

/// [`name_desktop`] for an Observe or Query document sent as written.
fn name_absent_desktop(
    message: ClientMessage,
    option: Option<DesktopSelector>,
) -> Result<ClientMessage, Value> {
    match message {
        ClientMessage::Observe {
            request_id,
            mut request,
        } => {
            name_desktop(&mut request.desktop, option, request_id)?;
            Ok(ClientMessage::Observe {
                request_id,
                request,
            })
        }
        ClientMessage::Query {
            request_id,
            mut request,
        } => {
            name_desktop(&mut request.desktop, option, request_id)?;
            Ok(ClientMessage::Query {
                request_id,
                request,
            })
        }
        other => Ok(other),
    }
}

/// Captures one output of a desktop and writes the frame to `path`. A
/// refusal from the controller is returned as the value to print, and
/// nothing is written.
async fn save_screenshot(
    client: &PipelinedControllerClient,
    desktop_id: DesktopId,
    path: &Path,
    output: Option<String>,
) -> Result<Value, CliError> {
    let desktop = DesktopSelector::Existing { desktop_id };
    let output_id = match output {
        Some(output) => OutputId(output),
        None => {
            let queried = client
                .request(ClientMessage::Query {
                    request_id: RequestId::new(2),
                    request: QueryRequest {
                        include_windows: false,
                        desktop: Some(desktop),
                    },
                })
                .await?;
            let ServerMessage::Queried { result, .. } = queried else {
                return Ok(serde_json::to_value(queried)?);
            };
            result
                .outputs
                .iter()
                .find(|output| output.focused)
                .or_else(|| result.outputs.first())
                .map(|output| output.id.clone())
                .ok_or(CliError::NoOutput(desktop_id))?
        }
    };
    let observed = client
        .request(ClientMessage::Observe {
            request_id: RequestId::new(3),
            request: ObserveRequest {
                source: SourceSelector::Output { output_id },
                continue_from: None,
                include_accessibility: false,
                accessibility_window: None,
                desktop: Some(desktop),
            },
        })
        .await?;
    let ServerMessage::Observed { observation, .. } = observed else {
        return Ok(serde_json::to_value(observed)?);
    };
    let image = base64::engine::general_purpose::STANDARD
        .decode(&observation.image.data_base64)
        .map_err(CliError::UnreadableImage)?;
    write_owner_only(path, &image).map_err(|error| CliError::Screenshot {
        path: path.to_owned(),
        error,
    })?;
    Ok(serde_json::json!({
        "type": "screenshot_saved",
        "desktop_id": observation.desktop_id,
        "output_id": observation.stable_output_id,
        "mime_type": observation.image.mime_type,
        "path": path,
    }))
}

/// Writes `contents` to `path`, readable and writable by its owner alone
/// whether the file is new or replaced.
fn write_owner_only(path: &Path, contents: &[u8]) -> io::Result<()> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt, os::unix::fs::PermissionsExt};

    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    file.write_all(contents)
}

/// Replaces this process with the program, in the environment that places
/// it on its desktop. The controller recorded this process as launched
/// there when it handed the environment out, and the program keeps the
/// process identifier. Returns only when the program could not be run.
fn become_program(command: Vec<OsString>, environment: &LaunchEnvironment) -> CliError {
    let mut arguments = command.into_iter();
    let program = arguments
        .next()
        .expect("the command line requires a program to launch");
    let mut launch = std::process::Command::new(&program);
    launch.args(arguments).envs(&environment.set);
    for name in &environment.unset {
        launch.env_remove(name);
    }
    CliError::Launch {
        program,
        error: launch.exec(),
    }
}

/// Whether a value [`execute`] returned records a failed request: a
/// protocol error, a batch that did not complete, unfinished cleanup, or
/// a transport failure inside a composed result. The CLI exits unsuccessfully for these after
/// printing the whole value.
pub fn reports_failure(value: &Value) -> bool {
    match value["type"].as_str() {
        Some("error") => true,
        Some("stopped" | "handed_over" | "desktop_ended") => {
            !value["result"]["cleanup_limitation"].is_null()
        }
        Some("acted") => {
            value["result"]["stop_reason"] != "completed"
                || !value["result"]["completion_error"].is_null()
        }
        Some("act_stop") => {
            // Stop exists to cut the batch short, so a cancelled batch is the
            // expected outcome rather than a failure.
            let act = &value["act"];
            !act["result"]["completion_error"].is_null()
                || reports_failure(&value["stop"])
                || (act["type"] == "acted"
                    && !matches!(
                        act["result"]["stop_reason"].as_str(),
                        Some("completed" | "cancelled")
                    ))
                || act["type"] != "acted"
        }
        Some("act_handover") => {
            reports_failure(&value["act"]) || reports_failure(&value["handover"])
        }
        Some("transport_failure") => true,
        _ => false,
    }
}

fn read_document<T: DeserializeOwned>(
    path: &Path,
) -> Result<Result<T, serde_json::Error>, CliError> {
    let mut document = String::new();
    if path == Path::new("-") {
        io::stdin().read_to_string(&mut document)?;
    } else {
        document = fs::read_to_string(path)?;
    }
    Ok(serde_json::from_str(&document))
}

/// A replay has one fresh baseline, corresponding to the batch's grounding.
fn validate_replay_grounding(request: &mut ActRequest) -> Result<(), ProtocolError> {
    let saved = request.observation_id;
    if let Some(from) = replay_frame_references(request).find(|from| **from != saved) {
        return Err(ProtocolError {
            code: ErrorCode::StaleObservation,
            message: format!(
                "cannot replay frame observation {}: waldo act can only recreate the batch's grounding observation {}",
                from.get(),
                saved.get()
            ),
            retryable: false,
        });
    }
    Ok(())
}

fn replay_frame_references(request: &mut ActRequest) -> impl Iterator<Item = &mut ObservationId> {
    let waits = request
        .actions
        .iter_mut()
        .filter_map(|action| match action {
            Action::Wait { predicate, .. } => Some(predicate),
            _ => None,
        });
    waits
        .chain(&mut request.verification)
        .filter_map(|predicate| match predicate {
            Predicate::FrameChanged { from } => Some(from),
            _ => None,
        })
}

fn request_document<T: DeserializeOwned>(
    path: &Path,
    request_id: RequestId,
) -> Result<Result<T, Value>, CliError> {
    match read_document(path)? {
        Ok(request) => Ok(Ok(request)),
        Err(error) => Ok(Err(serde_json::to_value(ServerMessage::Error {
            request_id: Some(request_id),
            error: ProtocolError {
                code: ErrorCode::InvalidRequest,
                message: document_diagnostic(&error),
                retryable: false,
            },
        })?)),
    }
}

/// Says whether a request document is malformed JSON or the wrong shape,
/// and where.
fn document_diagnostic(error: &serde_json::Error) -> String {
    let kind = match error.classify() {
        serde_json::error::Category::Syntax | serde_json::error::Category::Eof => {
            "request document is not valid JSON"
        }
        serde_json::error::Category::Data | serde_json::error::Category::Io => {
            "request document does not match the protocol schema"
        }
    };
    format!("{kind}: {}", decode_error_detail(error))
}

/// Composes an Act response with the request that followed it. A transport
/// failure on either keeps the other's response, so receipts already
/// received are never lost.
fn json_envelope(
    kind: &str,
    acted: Result<ServerMessage, TransportError>,
    following_name: &str,
    following: Result<ServerMessage, TransportError>,
) -> Result<Value, CliError> {
    let render = |response: Result<ServerMessage, TransportError>| match response {
        Ok(message) => serde_json::to_value(message),
        Err(error) => Ok(serde_json::json!({
            "type": "transport_failure",
            "message": error.to_string(),
        })),
    };
    Ok(serde_json::json!({
        "type": kind,
        "act": render(acted)?,
        (following_name): render(following)?,
    }))
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::{Arguments, Command};

    #[test]
    fn act_needs_an_observation_taken_on_its_own_connection() {
        assert!(Arguments::try_parse_from(["waldo", "act", "batch.json"]).is_err());
    }

    #[test]
    fn act_can_ground_a_saved_batch_on_the_same_controller_connection() {
        let arguments =
            Arguments::try_parse_from(["waldo", "act", "batch.json", "--observe", "source.json"])
                .unwrap();

        assert!(matches!(
            arguments.command,
            Command::Act {
                observe: path,
                ..
            } if path == std::path::Path::new("source.json")
        ));
    }

    #[test]
    fn act_can_compose_stop_or_handover_without_changing_the_saved_document() {
        let cancelled = Arguments::try_parse_from([
            "waldo",
            "act",
            "batch.json",
            "--observe",
            "source.json",
            "--stop-after-ms",
            "25",
        ])
        .unwrap();
        let handed_over = Arguments::try_parse_from([
            "waldo",
            "act",
            "batch.json",
            "--observe",
            "source.json",
            "--handover-to",
            "7",
        ])
        .unwrap();

        assert!(matches!(
            cancelled.command,
            Command::Act {
                stop_after_ms: Some(25),
                handover_to: None,
                ..
            }
        ));
        assert!(matches!(
            handed_over.command,
            Command::Act {
                stop_after_ms: None,
                handover_to: Some(7),
                ..
            }
        ));
    }

    #[test]
    fn failed_requests_and_batches_are_reported_as_failures() {
        use serde_json::json;

        let acted =
            |stop_reason: &str| json!({"type": "acted", "result": {"stop_reason": stop_reason}});
        let stopped = json!({"type": "stopped", "result": {"released_sessions": [{"desktop_id": 1, "driving_session": 1}]}});
        let lost = json!({"type": "transport_failure", "message": "connection closed"});

        assert!(!super::reports_failure(&json!({"type": "queried"})));
        assert!(super::reports_failure(&json!({"type": "error"})));
        assert!(!super::reports_failure(&acted("completed")));
        assert!(super::reports_failure(&acted("execution_failed")));
        assert!(super::reports_failure(&acted("verification_failed")));
        assert!(!super::reports_failure(
            &json!({"type": "act_stop", "act": acted("cancelled"), "stop": stopped})
        ));
        assert!(super::reports_failure(
            &json!({"type": "act_stop", "act": acted("execution_failed"), "stop": stopped})
        ));
        assert!(super::reports_failure(
            &json!({"type": "act_stop", "act": acted("cancelled"), "stop": lost})
        ));
        assert!(super::reports_failure(
            &json!({"type": "act_handover", "act": acted("completed"), "handover": lost})
        ));
    }

    /// What an earlier lease left undone is news for the batch that is told
    /// of it, and no failure of its own.
    #[test]
    fn what_an_earlier_lease_left_does_not_fail_the_batch_that_is_told() {
        assert!(!super::reports_failure(&serde_json::json!({
            "type": "acted",
            "result": {
                "stop_reason": "completed",
                "previous_lease_limitation": "clipboard restoration failed"
            }
        })));
    }

    #[test]
    fn unfinished_cleanup_fails_direct_and_composed_requests() {
        use serde_json::json;

        for kind in ["stopped", "handed_over", "desktop_ended"] {
            let mut reply = json!({"type": kind, "result": {}});
            assert!(!super::reports_failure(&reply));
            reply["result"]["cleanup_limitation"] = json!("cleanup incomplete");
            assert!(super::reports_failure(&reply));
            let composed = match kind {
                "stopped" => json!({
                    "type": "act_stop",
                    "act": {"type": "acted", "result": {"stop_reason": "cancelled"}},
                    "stop": reply
                }),
                "handed_over" => json!({
                    "type": "act_handover",
                    "act": {"type": "acted", "result": {"stop_reason": "completed"}},
                    "handover": reply
                }),
                _ => continue,
            };
            assert!(super::reports_failure(&composed));
        }
    }

    #[test]
    fn cancellation_does_not_hide_independent_completion_errors() {
        use serde_json::json;
        for code in ["backend_failure", "verification_failed"] {
            let act = json!({"type":"acted", "result": {
                "stop_reason":"cancelled",
                "completion_error":{"code":code,"message":"completion failed","retryable":false}
            }});
            assert!(super::reports_failure(&act));
            assert!(
                super::reports_failure(&json!({
                    "type":"act_stop", "act":act,
                    "stop":{"type":"stopped","result":{"released_sessions":[{"desktop_id":1,"driving_session":1}]}}
                })),
                "{code} must survive expected cancellation"
            );
        }
    }

    #[test]
    fn document_diagnostics_say_whether_json_or_shape_failed() {
        let syntax = serde_json::from_str::<waldo_protocol::ActRequest>("{").unwrap_err();
        let shape = serde_json::from_str::<waldo_protocol::ActRequest>("{}").unwrap_err();

        assert!(
            super::document_diagnostic(&syntax).starts_with("request document is not valid JSON")
        );
        assert!(
            super::document_diagnostic(&shape)
                .starts_with("request document does not match the protocol schema")
        );
    }

    #[test]
    fn socket_override_is_global() {
        let arguments =
            Arguments::try_parse_from(["waldo", "query", "--socket", "/tmp/waldo.sock"]).unwrap();

        assert_eq!(
            arguments.socket.unwrap(),
            std::path::Path::new("/tmp/waldo.sock")
        );
    }
}
