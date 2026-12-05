use std::{
    io::{self, BufReader},
    os::unix::net::UnixStream,
    time::{Duration, Instant},
};

use niri_ipc::{Action as NiriAction, Reply, Request, Response, SizeChange, WorkspaceReferenceArg};
use waldo_action::{ActionExecution, ActionExecutionFailure, ActionExecutor};
use waldo_controller::ExecutionToken;
use waldo_endpoints::{DesktopEndpoints, connect_local_socket_while};
use waldo_protocol::{Action, ActionRoute, ProtocolError, WindowOperation, WorkspaceOperation};

use crate::ipc;

/// Executes the Waldo actions Niri can target positively: window actions by
/// window ID and workspace actions by workspace ID.
#[derive(Clone, Debug)]
pub struct NiriActionExecutor {
    endpoints: DesktopEndpoints,
}

impl NiriActionExecutor {
    pub fn new(endpoints: DesktopEndpoints) -> Self {
        Self { endpoints }
    }
}

impl ActionExecutor for NiriActionExecutor {
    fn execute(
        &self,
        action: &Action,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        self.execute_with_recheck(action, &|| Ok(()), cancellation)
    }

    fn execute_with_recheck(
        &self,
        action: &Action,
        recheck: &dyn Fn() -> Result<(), ActionExecutionFailure>,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        // A translated resize changes its own grounding once the width is
        // applied. Keep its IPC connection so the height has no second
        // accept-queue wait against the original observation.
        let mut connection = None;
        execute_with(action, cancellation, |request, cancellation| {
            let (stream, waited) = match &mut connection {
                Some(stream) => (stream, false),
                empty => {
                    let (stream, waited) = connect_to_niri(&self.endpoints, cancellation)?;
                    (empty.insert(stream), waited)
                }
            };
            dispatch(stream, request, cancellation, waited, recheck)
        })
    }

    fn supports(&self, route: ActionRoute) -> bool {
        route == ActionRoute::NiriIpc
    }
}

fn execute_with(
    action: &Action,
    cancellation: &ExecutionToken,
    mut send: impl FnMut(Request, &ExecutionToken) -> Result<Reply, ActionExecutionFailure>,
) -> Result<ActionExecution, ActionExecutionFailure> {
    if cancellation.is_cancelled() {
        return Err(ActionExecutionFailure::not_executed(cancelled()));
    }
    let requests = translate(action).map_err(ActionExecutionFailure::not_executed)?;
    for (index, request) in requests.into_iter().enumerate() {
        if cancellation.is_cancelled() {
            let failure = ActionExecutionFailure::not_executed(cancelled());
            return Err(if index == 0 {
                failure
            } else {
                partial_execution(failure)
            });
        }
        let reply = send(request, cancellation).map_err(|failure| {
            if index == 0 {
                failure
            } else {
                partial_execution(failure)
            }
        })?;
        match reply {
            Ok(Response::Handled) => {}
            Ok(_) => {
                return Err(ActionExecutionFailure::indeterminate(
                    ActionRoute::NiriIpc,
                    ProtocolError::backend_failure(
                        "Niri returned an unexpected response after action dispatch",
                        false,
                    ),
                ));
            }
            Err(message) if index == 0 => {
                return Err(ActionExecutionFailure::not_executed(
                    ProtocolError::backend_failure(
                        format!("Niri rejected the action: {message}"),
                        false,
                    ),
                ));
            }
            Err(message) => {
                return Err(ActionExecutionFailure::indeterminate(
                    ActionRoute::NiriIpc,
                    ProtocolError::backend_failure(
                        format!(
                            "Niri rejected a later resize step after changing the window: {message}"
                        ),
                        false,
                    ),
                ));
            }
        }
    }
    Ok(ActionRoute::NiriIpc.into())
}

fn partial_execution(failure: ActionExecutionFailure) -> ActionExecutionFailure {
    let error = match failure {
        ActionExecutionFailure::NotExecuted { error }
        | ActionExecutionFailure::Indeterminate { error, .. } => error,
    };
    ActionExecutionFailure::indeterminate(
        ActionRoute::NiriIpc,
        ProtocolError {
            message: format!(
                "Niri changed part of the requested window size: {}",
                error.message
            ),
            ..error
        },
    )
}

fn connect_to_niri(
    endpoints: &DesktopEndpoints,
    cancellation: &ExecutionToken,
) -> Result<(BufReader<UnixStream>, bool), ActionExecutionFailure> {
    let path = endpoints.niri_socket().map_err(|error| {
        ActionExecutionFailure::not_executed(ProtocolError::backend_failure(
            error.to_string(),
            true,
        ))
    })?;
    let mut waited = false;
    let stream =
        connect_local_socket_while(path, Instant::now() + Duration::from_secs(1), |retrying| {
            waited = retrying;
            !cancellation.is_cancelled()
        })
        .map_err(|error| {
            ActionExecutionFailure::not_executed(if cancellation.is_cancelled() {
                cancelled()
            } else {
                transport_failure("connect to Niri", error)
            })
        })?;
    Ok((BufReader::new(stream), waited))
}

fn dispatch(
    stream: &mut BufReader<UnixStream>,
    request: Request,
    cancellation: &ExecutionToken,
    waited: bool,
    recheck: &dyn Fn() -> Result<(), ActionExecutionFailure>,
) -> Result<Reply, ActionExecutionFailure> {
    let message = ipc::encode_request(&request).map_err(|error| {
        ActionExecutionFailure::not_executed(ProtocolError::backend_failure(
            format!("could not encode Niri action: {error}"),
            false,
        ))
    })?;
    let grounding = if waited && !cancellation.is_cancelled() {
        recheck()
    } else {
        Ok(())
    };
    if cancellation.is_cancelled() {
        return Err(ActionExecutionFailure::not_executed(cancelled()));
    }
    grounding?;
    let write_deadline = Instant::now() + Duration::from_secs(1);
    ipc::write_request(stream.get_mut(), &message, write_deadline).map_err(|error| {
        ActionExecutionFailure::not_executed(transport_failure("send the Niri action", error))
    })?;
    // The newline makes this request actionable. Cancellation cannot retract it,
    // so await a bounded authoritative reply and keep any lost reply honest.
    read_dispatched_reply(stream, Duration::from_secs(2))
}

fn read_dispatched_reply(
    stream: &mut BufReader<UnixStream>,
    timeout: Duration,
) -> Result<Reply, ActionExecutionFailure> {
    ipc::read_reply(stream, Instant::now() + timeout).map_err(|error| match error.kind() {
        io::ErrorKind::TimedOut => ActionExecutionFailure::indeterminate(
            ActionRoute::NiriIpc,
            ProtocolError::backend_failure(
                "Niri did not acknowledge the dispatched action before the reply deadline",
                true,
            ),
        ),
        io::ErrorKind::UnexpectedEof => ActionExecutionFailure::indeterminate(
            ActionRoute::NiriIpc,
            ProtocolError::backend_failure(
                "Niri IPC closed after dispatch without returning a complete action response",
                true,
            ),
        ),
        io::ErrorKind::InvalidData => ActionExecutionFailure::indeterminate(
            ActionRoute::NiriIpc,
            ProtocolError::backend_failure(
                format!("Niri returned an invalid action response: {error}"),
                false,
            ),
        ),
        _ => indeterminate_transport_failure("read the Niri action response", error),
    })
}

/// Checks arguments Niri cannot represent before inspecting the desktop.
pub fn validate_action_shape(action: &Action) -> Result<(), ProtocolError> {
    match action {
        Action::Window { .. } | Action::Workspace { .. } => translate(action).map(|_| ()),
        _ => Ok(()),
    }
}

fn translate(action: &Action) -> Result<Vec<Request>, ProtocolError> {
    let actions = match action {
        Action::Window {
            window_id,
            operation,
        } => {
            let id = window_id.0.parse::<u64>().map_err(|_| {
                ProtocolError::invalid_request(
                    "window IDs supplied to Niri must be unsigned integers",
                )
            })?;
            match operation {
                WindowOperation::Focus {} => vec![NiriAction::FocusWindow { id }],
                WindowOperation::Close {} => vec![NiriAction::CloseWindow { id: Some(id) }],
                WindowOperation::MoveToWorkspace { workspace_id } => {
                    vec![NiriAction::MoveWindowToWorkspace {
                        window_id: Some(id),
                        reference: WorkspaceReferenceArg::Id(workspace_id.get()),
                        focus: false,
                    }]
                }
                WindowOperation::MoveToOutput { output } => {
                    vec![NiriAction::MoveWindowToMonitor {
                        id: Some(id),
                        output: output.clone(),
                    }]
                }
                WindowOperation::SetSize { width, height } => {
                    let width = fixed_size(*width)?;
                    let height = fixed_size(*height)?;
                    vec![
                        NiriAction::SetWindowWidth {
                            id: Some(id),
                            change: SizeChange::SetFixed(width),
                        },
                        NiriAction::SetWindowHeight {
                            id: Some(id),
                            change: SizeChange::SetFixed(height),
                        },
                    ]
                }
            }
        }
        Action::Workspace {
            workspace_id,
            operation,
        } => match operation {
            WorkspaceOperation::Focus {} => vec![NiriAction::FocusWorkspace {
                reference: WorkspaceReferenceArg::Id(workspace_id.get()),
            }],
            WorkspaceOperation::MoveToOutput { output } => {
                vec![NiriAction::MoveWorkspaceToMonitor {
                    output: output.clone(),
                    reference: Some(WorkspaceReferenceArg::Id(workspace_id.get())),
                }]
            }
        },
        _ => {
            return Err(ProtocolError::unsupported_capability(
                "this action has no Niri IPC route",
            ));
        }
    };
    Ok(actions.into_iter().map(Request::Action).collect())
}

fn fixed_size(value: u32) -> Result<i32, ProtocolError> {
    if value == 0 {
        return Err(ProtocolError::invalid_request(
            "window dimensions must be greater than zero",
        ));
    }
    i32::try_from(value).map_err(|_| {
        ProtocolError::invalid_request("window dimension exceeds Niri's supported range")
    })
}

fn transport_failure(operation: &str, error: io::Error) -> ProtocolError {
    ProtocolError::backend_failure(
        format!("Niri IPC failed while trying to {operation}: {error}"),
        true,
    )
}

fn indeterminate_transport_failure(operation: &str, error: io::Error) -> ActionExecutionFailure {
    ActionExecutionFailure::indeterminate(ActionRoute::NiriIpc, transport_failure(operation, error))
}

fn cancelled() -> ProtocolError {
    ProtocolError::cancelled("the action batch was cancelled before Niri dispatch")
}

#[cfg(test)]
mod tests {
    use niri_ipc::{Action as NiriAction, Request, Response, SizeChange, WorkspaceReferenceArg};
    use waldo_action::ActionExecutionFailure;
    use waldo_protocol::{
        Action, ActionRoute, ErrorCode, WindowId, WindowOperation, WorkspaceId, WorkspaceOperation,
    };

    use super::{execute_with, translate};
    use waldo_controller::{Controller, ExecutionToken};

    fn window(operation: WindowOperation) -> Action {
        Action::Window {
            window_id: WindowId("42".into()),
            operation,
        }
    }

    #[test]
    fn translates_targeted_focus_close_and_moves() {
        assert!(matches!(
            translate(&window(WindowOperation::Focus {})),
            Ok(requests) if matches!(
                requests.as_slice(),
                [Request::Action(NiriAction::FocusWindow { id: 42 })]
            )
        ));
        assert!(matches!(
            translate(&window(WindowOperation::Close {})),
            Ok(requests) if matches!(
                requests.as_slice(),
                [Request::Action(NiriAction::CloseWindow { id: Some(42) })]
            )
        ));
        assert!(matches!(
            translate(&window(WindowOperation::MoveToWorkspace {
                workspace_id: WorkspaceId::new(7),
            })),
            Ok(requests) if matches!(
                requests.as_slice(),
                [Request::Action(NiriAction::MoveWindowToWorkspace {
                    window_id: Some(42),
                    reference: WorkspaceReferenceArg::Id(7),
                    focus: false,
                })]
            )
        ));
        assert!(matches!(
            translate(&window(WindowOperation::MoveToOutput {
                output: "DP-2".into(),
            })),
            Ok(requests) if matches!(
                requests.as_slice(),
                [Request::Action(NiriAction::MoveWindowToMonitor {
                    id: Some(42),
                    output,
                })] if output == "DP-2"
            )
        ));
    }

    #[test]
    fn translates_resize_and_workspace_actions() {
        assert!(matches!(
            translate(&window(WindowOperation::SetSize {
                width: 800,
                height: 600,
            })),
            Ok(requests) if matches!(
                requests.as_slice(),
                [
                    Request::Action(NiriAction::SetWindowWidth {
                        id: Some(42),
                        change: SizeChange::SetFixed(800),
                    }),
                    Request::Action(NiriAction::SetWindowHeight {
                        id: Some(42),
                        change: SizeChange::SetFixed(600),
                    }),
                ]
            )
        ));
        assert!(matches!(
            translate(&Action::Workspace {
                workspace_id: WorkspaceId::new(7),
                operation: WorkspaceOperation::Focus {},
            }),
            Ok(requests) if matches!(
                requests.as_slice(),
                [Request::Action(NiriAction::FocusWorkspace {
                    reference: WorkspaceReferenceArg::Id(7),
                })]
            )
        ));
    }

    #[test]
    fn rejects_invalid_ids_sizes_and_non_niri_actions() {
        let invalid = Action::Window {
            window_id: WindowId("not-niri".into()),
            operation: WindowOperation::Focus {},
        };
        assert_eq!(
            translate(&invalid).unwrap_err().code,
            ErrorCode::InvalidRequest
        );
        assert_eq!(
            translate(&window(WindowOperation::SetSize {
                width: 0,
                height: 600,
            }))
            .unwrap_err()
            .code,
            ErrorCode::InvalidRequest
        );
        assert_eq!(
            translate(&Action::KeyChord {
                keys: vec!["Ctrl".into(), "L".into()],
            })
            .unwrap_err()
            .code,
            ErrorCode::UnsupportedCapability
        );
    }

    #[test]
    fn executor_reports_the_niri_route_after_successful_dispatch() {
        let result = execute_with(
            &window(WindowOperation::Focus {}),
            &test_token(),
            |request, _| {
                assert!(matches!(
                    request,
                    Request::Action(NiriAction::FocusWindow { id: 42 })
                ));
                Ok(Ok(Response::Handled))
            },
        );
        assert_eq!(result, Ok(ActionRoute::NiriIpc.into()));
    }

    #[test]
    fn executor_maps_rejection_transport_failure_and_cancellation() {
        let rejected = execute_with(&window(WindowOperation::Focus {}), &test_token(), |_, _| {
            Ok(Err("window vanished".into()))
        })
        .unwrap_err();
        assert!(matches!(
            rejected,
            ActionExecutionFailure::NotExecuted { error }
                if error.code == ErrorCode::BackendFailure && !error.retryable
        ));

        let transport = execute_with(&window(WindowOperation::Focus {}), &test_token(), |_, _| {
            Err(super::indeterminate_transport_failure(
                "read test response",
                std::io::Error::new(std::io::ErrorKind::ConnectionReset, "socket closed"),
            ))
        })
        .unwrap_err();
        assert!(matches!(
            transport,
            ActionExecutionFailure::Indeterminate {
                route: ActionRoute::NiriIpc,
                error,
            } if error.code == ErrorCode::BackendFailure && error.retryable
        ));

        let token = test_token();
        token.cancel();
        let cancelled = execute_with(&window(WindowOperation::Focus {}), &token, |_, _| {
            panic!("a cancelled action must not reach Niri")
        })
        .unwrap_err();
        assert!(matches!(
            cancelled,
            ActionExecutionFailure::NotExecuted { error }
                if error.code == ErrorCode::Cancelled
        ));
    }

    #[test]
    fn resize_reports_indeterminate_when_only_one_dimension_changed() {
        let mut dispatched = 0;
        let failure = execute_with(
            &window(WindowOperation::SetSize {
                width: 800,
                height: 600,
            }),
            &test_token(),
            |_, _| {
                dispatched += 1;
                if dispatched == 1 {
                    Ok(Ok(Response::Handled))
                } else {
                    Ok(Err("height rejected".into()))
                }
            },
        )
        .unwrap_err();

        assert_eq!(dispatched, 2);
        assert!(matches!(
            failure,
            ActionExecutionFailure::Indeterminate {
                route: ActionRoute::NiriIpc,
                error,
            } if error.message.contains("later resize step")
        ));
    }

    #[test]
    fn resize_uses_the_same_niri_connection_for_both_dimensions() {
        let result = resize_with_height_reply(Some(b"{\"Ok\":\"Handled\"}\n"));
        assert_eq!(result, Ok(ActionRoute::NiriIpc.into()));
    }

    #[test]
    fn resize_reports_partial_execution_when_the_height_reply_is_rejected_or_lost() {
        let rejected = resize_with_height_reply(Some(b"{\"Err\":\"height rejected\"}\n"));
        assert!(matches!(
            rejected,
            Err(ActionExecutionFailure::Indeterminate { route: ActionRoute::NiriIpc, error })
                if error.message.contains("height rejected")
        ));
        let lost = resize_with_height_reply(None);
        assert!(matches!(
            lost,
            Err(ActionExecutionFailure::Indeterminate { route: ActionRoute::NiriIpc, error })
                if error.message.contains("changed part of the requested window size")
                    && error.message.contains("closed after dispatch")
        ));
    }

    fn resize_with_height_reply(
        height_reply: Option<&'static [u8]>,
    ) -> Result<waldo_action::ActionExecution, ActionExecutionFailure> {
        use std::{
            fs,
            io::{BufRead, BufReader, ErrorKind, Write},
            os::unix::net::UnixListener,
            sync::mpsc,
            thread,
            time::{Duration, Instant, SystemTime, UNIX_EPOCH},
        };

        use waldo_action::ActionExecutor;

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!("wr-{}-{nonce:x}", std::process::id()));
        fs::create_dir(&directory).unwrap();
        let path = directory.join("niri.sock");
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let executor = super::NiriActionExecutor::new(super::DesktopEndpoints::new(
            Default::default(),
            path.clone(),
            String::new(),
        ));
        let (finished, executor_done) = mpsc::channel::<()>();
        let peer = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            let stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break Some(stream),
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {
                        if executor_done.try_recv() != Err(mpsc::TryRecvError::Empty)
                            || Instant::now() >= deadline
                        {
                            break None;
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("could not accept Niri fixture connection: {error}"),
                }
            };
            // A second connect must fail before the height request.
            drop(listener);
            fs::remove_file(path).unwrap();
            fs::remove_dir(directory).unwrap();
            let Some(stream) = stream else { return false };
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut stream = BufReader::new(stream);
            for (expected, reply) in [
                (
                    NiriAction::SetWindowWidth {
                        id: Some(42),
                        change: SizeChange::SetFixed(800),
                    },
                    Some(b"{\"Ok\":\"Handled\"}\n".as_slice()),
                ),
                (
                    NiriAction::SetWindowHeight {
                        id: Some(42),
                        change: SizeChange::SetFixed(600),
                    },
                    height_reply,
                ),
            ] {
                let mut line = String::new();
                stream.read_line(&mut line).unwrap();
                assert_eq!(
                    line.trim(),
                    serde_json::to_string(&Request::Action(expected)).unwrap()
                );
                if let Some(reply) = reply {
                    stream.get_mut().write_all(reply).unwrap();
                }
            }
            true
        });

        let result = executor.execute(
            &window(WindowOperation::SetSize {
                width: 800,
                height: 600,
            }),
            &test_token(),
        );
        drop(finished);
        assert!(peer.join().unwrap(), "resize never connected: {result:?}");
        result
    }

    #[test]
    fn a_connection_that_waited_sends_nothing_if_grounding_changed() {
        use std::{io::Read, os::unix::net::UnixStream};

        let (client, mut server) = UnixStream::pair().unwrap();
        let mut client = super::BufReader::new(client);
        let failure = ActionExecutionFailure::not_executed(
            waldo_protocol::ProtocolError::backend_failure("grounding changed", false),
        );
        let result = super::dispatch(
            &mut client,
            Request::Action(NiriAction::FocusWindow { id: 42 }),
            &test_token(),
            true,
            &|| Err(failure.clone()),
        );
        drop(client);
        let mut bytes = Vec::new();
        server.read_to_end(&mut bytes).unwrap();
        assert_eq!(result.unwrap_err(), failure);
        assert!(bytes.is_empty(), "unexpected Niri request: {bytes:?}");
    }

    /// A Niri socket in a fresh directory whose accept queue is full: the
    /// directory, the listener, the connection that fills the queue, and an
    /// executor that reaches the socket.
    fn full_niri_queue() -> (
        std::path::PathBuf,
        std::os::unix::net::UnixListener,
        std::os::unix::net::UnixStream,
        super::NiriActionExecutor,
    ) {
        use nix::sys::socket::{Backlog, listen};

        let directory =
            nix::unistd::mkdtemp(&std::env::temp_dir().join("waldo-niri-queue-XXXXXX")).unwrap();
        let path = directory.join("niri.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        listen(&listener, Backlog::new(0).unwrap()).unwrap();
        let queued = std::os::unix::net::UnixStream::connect(&path).unwrap();
        let executor = super::NiriActionExecutor::new(super::DesktopEndpoints::new(
            Default::default(),
            path,
            String::new(),
        ));
        (directory, listener, queued, executor)
    }

    #[test]
    fn a_connection_that_waited_on_a_full_queue_rechecks_before_sending() {
        use std::{
            io::{ErrorKind, Read},
            sync::atomic::{AtomicBool, Ordering},
            thread,
            time::{Duration, Instant},
        };
        use waldo_action::ActionExecutor;

        let (directory, listener, queued, executor) = full_niri_queue();
        // Frees the queue once the executor has waited on it, then takes
        // the executor's connection and keeps whatever it sends.
        let peer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            let (_first, _) = listener.accept().unwrap();
            drop(queued);
            listener.set_nonblocking(true).unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline, "the executor never connected");
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("accept the executor: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut sent = Vec::new();
            stream.read_to_end(&mut sent).unwrap();
            sent
        });
        let failure = ActionExecutionFailure::not_executed(
            waldo_protocol::ProtocolError::backend_failure("grounding changed", false),
        );
        let rechecked = AtomicBool::new(false);

        let result = executor.execute_with_recheck(
            &window(WindowOperation::Focus {}),
            &|| {
                rechecked.store(true, Ordering::SeqCst);
                Err(failure.clone())
            },
            &test_token(),
        );
        let sent = peer.join().unwrap();
        std::fs::remove_dir_all(directory).unwrap();

        assert!(rechecked.load(Ordering::SeqCst), "{result:?}");
        assert_eq!(result.unwrap_err(), failure);
        assert!(sent.is_empty(), "unexpected Niri request: {sent:?}");
    }

    #[test]
    fn a_stop_while_waiting_on_a_full_queue_ends_the_wait_unsent() {
        use std::{
            thread,
            time::{Duration, Instant},
        };
        use waldo_action::ActionExecutor;

        let (directory, _listener, _queued, executor) = full_niri_queue();
        let token = test_token();
        let stop = {
            let token = token.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(50));
                token.cancel();
            })
        };
        let started = Instant::now();

        let result = executor.execute_with_recheck(
            &window(WindowOperation::Focus {}),
            &|| panic!("a stopped action must not be rechecked"),
            &token,
        );
        let took = started.elapsed();
        stop.join().unwrap();
        std::fs::remove_dir_all(directory).unwrap();

        assert!(
            matches!(
                &result,
                Err(ActionExecutionFailure::NotExecuted { error })
                    if error.code == ErrorCode::Cancelled
            ),
            "{result:?}"
        );
        // The connect's own deadline is a second away.
        assert!(took < Duration::from_millis(500), "took {took:?}");
    }

    #[test]
    fn a_stalled_post_dispatch_reply_becomes_indeterminate() {
        let (client, _server) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut client = super::BufReader::new(client);

        let failure =
            super::read_dispatched_reply(&mut client, std::time::Duration::from_millis(75))
                .unwrap_err();
        assert!(matches!(
            failure,
            ActionExecutionFailure::Indeterminate {
                route: ActionRoute::NiriIpc,
                error,
            } if error.code == ErrorCode::BackendFailure
        ));
    }

    #[test]
    #[ignore = "requires a live Niri IPC socket"]
    fn live_niri_transport_round_trips_a_read_only_request() {
        let token = test_token();
        let endpoints = super::DesktopEndpoints::from_process_environment();
        let (mut stream, waited) = super::connect_to_niri(&endpoints, &token).unwrap();
        assert!(matches!(
            super::dispatch(&mut stream, Request::Version, &token, waited, &|| Ok(())),
            Ok(Ok(Response::Version(_)))
        ));
        assert!(matches!(
            super::dispatch(&mut stream, Request::Outputs, &token, false, &|| Ok(())),
            Ok(Ok(Response::Outputs(_)))
        ));
    }

    fn test_token() -> ExecutionToken {
        let mut controller = Controller::new(std::time::Duration::from_secs(30));
        let connection = controller.connect();
        controller
            .begin_execution(
                controller.live_desktop(),
                connection,
                std::time::Duration::ZERO,
            )
            .unwrap()
            .cancellation()
            .clone()
    }
}
