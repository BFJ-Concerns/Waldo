use waldo_controller::{Controller, LeaseError};
use waldo_protocol::{
    ClientMessage, ConnectionId, DesktopId, DesktopKind, DesktopSelector, EndDesktopResult,
    ErrorCode, HandoverResult, ProtocolError, QueryResult, ReleasedSession, RequestId,
    ServerMessage, StartDesktopResult, StopResult,
};

use crate::{
    act::{LAPSED_LEASE_LEFT, act},
    desktop::DesktopEnd,
    observe::{observe, validate_observe_shape},
    server::{ServiceState, enable_capture_capability},
};

/// A request's answer, as it is to be written.
pub(crate) struct Reply {
    pub message: ServerMessage,
    /// What the message says a clean-up left undone on each desktop, for telling
    /// it elsewhere where the message cannot be written.
    pub unrestored: Vec<(DesktopId, String)>,
}

impl From<ServerMessage> for Reply {
    fn from(message: ServerMessage) -> Self {
        Self {
            message,
            unrestored: Vec::new(),
        }
    }
}

/// Serves one request. `peer_process` is the kernel-reported process of the
/// connection's client, which a launch records as the launched program.
pub(crate) async fn answer(
    message: ClientMessage,
    state: &ServiceState,
    connection_id: ConnectionId,
    peer_process: u32,
    act_ready: Option<tokio::sync::oneshot::Sender<()>>,
) -> Reply {
    if !matches!(message, ClientMessage::ListDesktops { .. }) {
        {
            let mut controller = state.controller.lock().await;
            if let Some(desktop) = activity_desktop(&message, &controller, connection_id) {
                controller.record_lease_request(desktop, connection_id, state.elapsed());
            }
        }
        state.cleanup_expired_lease().await;
    }
    if let ClientMessage::Stop { request_id, .. } = message {
        return stop(request_id, state, connection_id).await;
    }
    let act_desktop = match &message {
        ClientMessage::Act { request, .. } => state
            .controller
            .lock()
            .await
            .observation_desktop(connection_id, request.observation_id),
        _ => None,
    };
    let message = dispatch(message, state, connection_id, peer_process, act_ready).await;
    let unrestored = match &message {
        // An earlier lease's, which this reply was the only one to carry.
        ServerMessage::Acted { result, .. } => act_desktop.zip(
            result
                .previous_lease_limitation
                .as_deref()
                .and_then(|told| told.strip_prefix(LAPSED_LEASE_LEFT))
                .map(str::to_owned),
        ),
        ServerMessage::HandedOver { result, .. } => {
            let states = state.controller.lock().await.desktop_states();
            states
                .iter()
                .find(|desktop| desktop.driving_session == Some(result.driving_session))
                .map(|desktop| desktop.id)
                .zip(result.cleanup_limitation.clone())
        }
        ServerMessage::DesktopEnded { result, .. } => result
            .cleanup_limitation
            .clone()
            .map(|limitation| (result.desktop_id, limitation)),
        _ => None,
    };
    Reply {
        unrestored: unrestored.into_iter().collect(),
        ..Reply::from(message)
    }
}

/// Serves any request but a Stop, which [`answer`] serves itself.
async fn dispatch(
    message: ClientMessage,
    state: &ServiceState,
    connection_id: ConnectionId,
    peer_process: u32,
    act_ready: Option<tokio::sync::oneshot::Sender<()>>,
) -> ServerMessage {
    let request_id = message.request_id();
    match message {
        ClientMessage::Hello { .. } => ServerMessage::Error {
            request_id: Some(request_id),
            error: ProtocolError::invalid_request("hello is only valid as the first message"),
        },
        ClientMessage::Observe { request, .. } => {
            if let Err(error) = validate_observe_shape(&request) {
                return error_response(request_id, error);
            }
            let asked = request.desktop;
            let desktop = match state.select_desktop(asked, connection_id).await {
                Ok(desktop) => desktop,
                Err(error) => return error_response(request_id, error),
            };
            let answer = observe(request_id, request, state, &desktop, connection_id).await;
            state.desktops.tell_of_end(desktop.id, asked, answer)
        }
        ClientMessage::Act { request, .. } => {
            let desktop = state
                .controller
                .lock()
                .await
                .observation_desktop(connection_id, request.observation_id);
            let answer = act(request_id, request, state, connection_id, act_ready).await;
            match desktop {
                // Its observation names the desktop: no other can serve it.
                Some(desktop_id) => state.desktops.tell_of_end(
                    desktop_id,
                    Some(DesktopSelector::Existing { desktop_id }),
                    answer,
                ),
                None => answer,
            }
        }
        ClientMessage::Query { request, .. } => {
            let desktop = match state.select_desktop(request.desktop, connection_id).await {
                Ok(desktop) => desktop,
                Err(error) => return error_response(request_id, error),
            };
            let inspector = std::sync::Arc::clone(&desktop.inspector);
            let live = desktop.id == state.desktops.live().id;
            let failed = |message| {
                state.desktops.tell_of_end(
                    desktop.id,
                    request.desktop,
                    inspection_error(request_id, message),
                )
            };
            let mut snapshot = match tokio::task::spawn_blocking(move || {
                if live {
                    inspector.inspect_for_query(request.include_windows)
                } else {
                    inspector.inspect(request.include_windows)
                }
            })
            .await
            {
                Ok(Ok(snapshot)) => snapshot,
                Ok(Err(error)) => return failed(error.to_string()),
                Err(error) => return failed(error.to_string()),
            };
            enable_capture_capability(&mut snapshot.capabilities, desktop.capturer.as_ref());
            crate::server::enable_action_capabilities(
                &mut snapshot.capabilities,
                desktop.executor.as_ref(),
            );
            merge_controller_capabilities(
                &mut snapshot.capabilities,
                &state.connected_capabilities(&desktop).await,
            );
            if !live {
                snapshot.capabilities.x11 = desktop.capabilities.x11.clone();
            }
            let controller = state.controller.lock().await;
            let driving = controller.driving_session(desktop.id);
            ServerMessage::Queried {
                request_id,
                result: Box::new(QueryResult {
                    desktop_id: desktop.id,
                    desktops: controller.desktop_states(),
                    capabilities: snapshot.capabilities,
                    profile: snapshot.profile,
                    outputs: snapshot.outputs,
                    workspaces: snapshot.workspaces,
                    windows: snapshot.windows,
                    focused_window: snapshot.focused_window,
                    keyboard_layouts: snapshot.keyboard_layouts,
                    active_keyboard_layout: snapshot.active_keyboard_layout,
                    driving_session: driving.map(|session| session.id()),
                    driving_connection: driving.map(|session| session.owner()),
                }),
            }
        }
        ClientMessage::Stop { .. } => unreachable!("a Stop is served by itself"),
        ClientMessage::Handover { request, .. } => {
            let desktop = match request.desktop {
                Some(selector) => state.select_desktop(Some(selector), connection_id).await,
                // A request naming no desktop transfers the one lease the
                // caller holds; holding several, it has to say which.
                None => {
                    let driven = state
                        .controller
                        .lock()
                        .await
                        .desktops_driven_by(connection_id);
                    match driven.as_slice() {
                        [] => return lease_error(request_id, LeaseError::NoActiveLease),
                        [desktop] => state.served_desktop(*desktop),
                        _ => Err(ProtocolError::invalid_request(
                            "this connection drives several desktops; name the one whose lease to hand over",
                        )),
                    }
                }
            };
            let desktop = match desktop {
                Ok(desktop) => desktop,
                Err(error) => return error_response(request_id, error),
            };
            let cleanup = {
                let mut controller = state.controller.lock().await;
                if let Err(error) =
                    controller.validate_handover(desktop.id, connection_id, request.target)
                {
                    return lease_error(request_id, error);
                }
                match controller.begin_session_cleanup(desktop.id, connection_id) {
                    Ok(cleanup) => cleanup,
                    Err(error) => return lease_error(request_id, error),
                }
            };
            state.wait_for_execution(desktop.id).await;
            let attempt = desktop.release_held_input(&cleanup);
            let previous_session = cleanup.session();
            let (handover, cleanup_limitation) =
                state.hand_over(cleanup, request.target, attempt).await;
            match handover {
                Ok(session) => ServerMessage::HandedOver {
                    request_id,
                    result: HandoverResult {
                        previous_session,
                        driving_session: session.id(),
                        owner: session.owner(),
                        cleanup_limitation,
                    },
                },
                Err(error) => {
                    let mut response = lease_error(request_id, error);
                    if let (ServerMessage::Error { error, .. }, Some(limitation)) =
                        (&mut response, cleanup_limitation)
                    {
                        error.message = format!("{}; {limitation}", error.message);
                    }
                    response
                }
            }
        }
        ClientMessage::ListDesktops { .. } => {
            let desktops = state
                .controller
                .lock()
                .await
                .desktop_states()
                .into_iter()
                .filter(|desktop| desktop.kind == DesktopKind::Private)
                .collect();
            ServerMessage::Desktops {
                request_id,
                desktops,
            }
        }
        ClientMessage::StartDesktop { .. } => {
            match state.start_private_desktop(connection_id).await {
                Ok(desktop) => ServerMessage::DesktopStarted {
                    request_id,
                    result: StartDesktopResult {
                        desktop_id: desktop.id,
                    },
                },
                Err(error) => error_response(request_id, error),
            }
        }
        ClientMessage::EndDesktop { request, .. } => {
            match state
                .end_private_desktop(request.desktop_id, DesktopEnd::Requested)
                .await
            {
                Ok(cleanup_limitation) => ServerMessage::DesktopEnded {
                    request_id,
                    result: EndDesktopResult {
                        desktop_id: request.desktop_id,
                        cleanup_limitation,
                    },
                },
                Err(error) => error_response(request_id, error),
            }
        }
        ClientMessage::PrepareLaunch { request, .. } => {
            match state.prepare_launch(request.desktop_id, peer_process).await {
                Ok(result) => ServerMessage::LaunchPrepared { request_id, result },
                Err(error) => error_response(request_id, error),
            }
        }
    }
}

/// Identifies the lease a request can keep before dispatch does any
/// inspection, starts a private desktop, or awaits expiry cleanup.
fn activity_desktop(
    message: &ClientMessage,
    controller: &Controller,
    connection: ConnectionId,
) -> Option<DesktopId> {
    let selector = match message {
        ClientMessage::Observe { request, .. } => request.desktop,
        ClientMessage::Query { request, .. } => request.desktop,
        ClientMessage::Act { request, .. } => {
            return controller.observation_desktop(connection, request.observation_id);
        }
        ClientMessage::Handover { request, .. } => match request.desktop {
            Some(selector) => Some(selector),
            None => {
                return match controller.desktops_driven_by(connection).as_slice() {
                    [desktop] => Some(*desktop),
                    _ => None,
                };
            }
        },
        ClientMessage::PrepareLaunch { request, .. } => return Some(request.desktop_id),
        ClientMessage::Hello { .. }
        | ClientMessage::Stop { .. }
        | ClientMessage::ListDesktops { .. }
        | ClientMessage::StartDesktop { .. }
        | ClientMessage::EndDesktop { .. } => return None,
    };
    match selector {
        None | Some(DesktopSelector::Private {}) => controller.private_desktop_of(connection),
        Some(DesktopSelector::Live {}) => Some(controller.live_desktop()),
        Some(DesktopSelector::Existing { desktop_id }) => Some(desktop_id),
    }
}

fn error_response(request_id: RequestId, error: ProtocolError) -> ServerMessage {
    ServerMessage::Error {
        request_id: Some(request_id),
        error,
    }
}

/// Carries into a fresh inspection what only the controller knows: the
/// accessibility backend it connected, and whether this machine can run a
/// private desktop.
fn merge_controller_capabilities(
    inspected: &mut waldo_protocol::Capabilities,
    controller: &waldo_protocol::Capabilities,
) {
    inspected.accessibility = controller.accessibility.clone();
    inspected.private_desktop = controller.private_desktop.clone();
}

fn inspection_error(request_id: RequestId, message: String) -> ServerMessage {
    ServerMessage::Error {
        request_id: Some(request_id),
        error: ProtocolError::backend_failure(message, true),
    }
}

async fn stop(request_id: RequestId, state: &ServiceState, connection_id: ConnectionId) -> Reply {
    // Stop ends the caller's driving on every desktop it drives and reaches
    // no other: the controller grants cleanup for the caller's own leases,
    // and a caller that holds none is granted none, so its Stop succeeds
    // having released nothing and touched no backend. A lease another
    // ending is already ending is waited for, so Stop answers only once
    // every lease it names has ended.
    let endings = match state.controller.lock().await.begin_stop(connection_id) {
        Ok(endings) => endings,
        Err(error) => return lease_error(request_id, error).into(),
    };
    let released_sessions = endings
        .iter()
        .map(|ending| ReleasedSession {
            desktop_id: ending.desktop(),
            driving_session: ending.session(),
        })
        .collect();
    let mut unrestored = Vec::new();
    for ending in endings {
        let desktop = ending.desktop();
        if let Some(limitation) = state.end_lease(ending).await {
            unrestored.push((desktop, limitation));
        }
    }
    let limitations: Vec<&str> = unrestored
        .iter()
        .map(|(_, limitation)| limitation.as_str())
        .collect();
    let message = ServerMessage::Stopped {
        request_id,
        result: StopResult {
            released_sessions,
            cleanup_limitation: (!limitations.is_empty()).then(|| limitations.join("; ")),
        },
    };
    Reply {
        unrestored,
        ..Reply::from(message)
    }
}

pub(crate) fn lease_error(request_id: RequestId, error: LeaseError) -> ServerMessage {
    let code = match error {
        LeaseError::UnknownConnection(_) => ErrorCode::UnknownConnection,
        LeaseError::UnknownDesktop(_) => ErrorCode::UnknownDesktop,
        LeaseError::LiveDesktop => ErrorCode::InvalidRequest,
        LeaseError::HeldBy(_) => ErrorCode::LeaseHeld,
        LeaseError::NoActiveLease | LeaseError::NotOwner { .. } => ErrorCode::NotLeaseOwner,
        LeaseError::ExecutionInProgress | LeaseError::CleanupInProgress => ErrorCode::LeaseHeld,
        LeaseError::ShuttingDown => ErrorCode::Cancelled,
        LeaseError::DesktopCodesExhausted => ErrorCode::Internal,
    };
    ServerMessage::Error {
        request_id: Some(request_id),
        error: ProtocolError {
            code,
            message: error.to_string(),
            retryable: matches!(error, LeaseError::HeldBy(_) | LeaseError::CleanupInProgress),
        },
    }
}

#[cfg(test)]
mod tests {
    use waldo_protocol::{BackendCapability, Capabilities};

    use super::merge_controller_capabilities;

    #[test]
    fn query_capabilities_preserve_the_controller_accessibility_probe() {
        let mut inspected = Capabilities::unavailable();
        inspected.accessibility = BackendCapability::unavailable("AT-SPI has not been probed");
        let mut controller = Capabilities::unavailable();
        controller.accessibility = BackendCapability {
            available: true,
            version: Some("2".into()),
            limitation: None,
        };

        merge_controller_capabilities(&mut inspected, &controller);

        assert_eq!(inspected.accessibility, controller.accessibility);
    }
}
