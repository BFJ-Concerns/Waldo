use waldo_controller::LeaseError;
use waldo_protocol::{
    ClientMessage, ConnectionId, EndDesktopResult, ErrorCode, HandoverResult, ProtocolError,
    QueryResult, RequestId, ServerMessage, StopResult,
};

use crate::{
    act::act,
    observe::observe,
    server::{ServiceState, enable_capture_capability},
};

/// Serves one request. `peer_process` is the kernel-reported process of the
/// connection's client, which a launch records as the launched program.
pub(crate) async fn dispatch(
    message: ClientMessage,
    state: &ServiceState,
    connection_id: ConnectionId,
    peer_process: u32,
    act_ready: Option<tokio::sync::oneshot::Sender<()>>,
) -> ServerMessage {
    let request_id = message.request_id();
    state.cleanup_expired_lease().await;
    match message {
        ClientMessage::Hello { .. } => ServerMessage::Error {
            request_id: Some(request_id),
            error: ProtocolError::invalid_request("hello is only valid as the first message"),
        },
        ClientMessage::Observe { request, .. } => {
            let desktop = match state.select_desktop(request.desktop, connection_id).await {
                Ok(desktop) => desktop,
                Err(error) => return error_response(request_id, error),
            };
            observe(
                request_id,
                request.source,
                request.continue_from,
                request.include_accessibility,
                state,
                &desktop,
                connection_id,
            )
            .await
        }
        ClientMessage::Act { request, .. } => {
            act(request_id, request, state, connection_id, act_ready).await
        }
        ClientMessage::Query { request, .. } => {
            let desktop = match state.select_desktop(request.desktop, connection_id).await {
                Ok(desktop) => desktop,
                Err(error) => return error_response(request_id, error),
            };
            let inspector = std::sync::Arc::clone(&desktop.inspector);
            let mut snapshot = match tokio::task::spawn_blocking(move || {
                inspector.inspect(request.include_windows)
            })
            .await
            {
                Ok(Ok(snapshot)) => snapshot,
                Ok(Err(error)) => return inspection_error(request_id, error.to_string()),
                Err(error) => return inspection_error(request_id, error.to_string()),
            };
            enable_capture_capability(&mut snapshot.capabilities, desktop.capturer.as_ref());
            crate::server::enable_action_capabilities(
                &mut snapshot.capabilities,
                desktop.executor.as_ref(),
            );
            merge_controller_capabilities(
                &mut snapshot.capabilities,
                &state.connected_capabilities(&desktop),
            );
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
        ClientMessage::Stop { .. } => stop(request_id, state, connection_id).await,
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
            let previous = {
                let mut controller = state.controller.lock().await;
                if let Err(error) =
                    controller.validate_handover(desktop.id, connection_id, request.target)
                {
                    return lease_error(request_id, error);
                }
                if let Err(error) = controller.begin_session_cleanup(desktop.id, connection_id) {
                    return lease_error(request_id, error);
                }
                controller
                    .driving_session(desktop.id)
                    .map(|session| session.id())
            };
            state.wait_for_execution(connection_id).await;
            let cleanup_limitation = desktop.executor.release_all();
            let mut controller = state.controller.lock().await;
            match controller.handover(desktop.id, connection_id, request.target, state.elapsed()) {
                Ok(session) => ServerMessage::HandedOver {
                    request_id,
                    result: HandoverResult {
                        previous_session: previous.expect("handover requires an active lease"),
                        driving_session: session.id(),
                        owner: session.owner(),
                        cleanup_limitation,
                    },
                },
                Err(error) => {
                    controller.abandon_session_cleanup(desktop.id, connection_id);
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
        ClientMessage::EndDesktop { request, .. } => {
            match state.end_private_desktop(request.desktop_id).await {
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
            match state.prepare_launch(request.desktop_id, peer_process) {
                Ok(result) => ServerMessage::LaunchPrepared { request_id, result },
                Err(error) => error_response(request_id, error),
            }
        }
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

async fn stop(
    request_id: RequestId,
    state: &ServiceState,
    connection_id: ConnectionId,
) -> ServerMessage {
    // Stop ends the caller's driving on every desktop it drives. A caller
    // that drives none has the live desktop's held input released instead,
    // as a Stop outside a driving session always has, unless another
    // connection drives the live desktop: the held input and clipboard there
    // are that connection's batch, and the caller is refused.
    //
    // Whether the caller may clean a desktop up is settled for every target
    // here, under one lock, so no executor is touched on a desktop the
    // caller has no claim to.
    let (targets, released) = {
        let mut controller = state.controller.lock().await;
        if !controller.is_connected(connection_id) {
            return lease_error(request_id, LeaseError::UnknownConnection(connection_id));
        }
        let mut targets = controller.desktops_driven_by(connection_id);
        if targets.is_empty() {
            targets.push(controller.live_desktop());
        }
        let mut released = Vec::new();
        for desktop in &targets {
            match controller.begin_session_cleanup(*desktop, connection_id) {
                Ok(()) => released.extend(
                    controller
                        .driving_session(*desktop)
                        .map(|session| session.id()),
                ),
                // Nobody drives the live desktop: there is no session to
                // end, and its held input is free to release.
                Err(LeaseError::NoActiveLease) => {}
                Err(error) => return lease_error(request_id, error),
            }
        }
        (targets, released)
    };
    state.wait_for_execution(connection_id).await;
    let mut limitations = Vec::new();
    for desktop in targets {
        if let Some(served) = state.desktops.get(desktop) {
            limitations.extend(served.executor.release_all());
        }
        let stopped = state.controller.lock().await.stop(desktop, connection_id);
        if let Err(error) = stopped
            && !matches!(
                error,
                LeaseError::NoActiveLease | LeaseError::UnknownDesktop(_)
            )
        {
            return lease_error(request_id, error);
        }
    }
    ServerMessage::Stopped {
        request_id,
        result: StopResult {
            // The wire names one released session; a caller that drove
            // several desktops is told the first.
            released_session: released.first().copied(),
            cleanup_limitation: (!limitations.is_empty()).then(|| limitations.join("; ")),
        },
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
