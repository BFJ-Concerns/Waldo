use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};

use tokio::sync::oneshot;
use waldo_action::{execute_batch, validate_grounding};
use waldo_controller::ObservationGrounding;
use waldo_protocol::{
    ActRequest, ActResult, Action, ApplicationFrameState, ApplicationOutcome, CompletionEvidence,
    ConnectionId, ErrorCode, EvidenceAgreement, MAX_ACTION_DURATION_MS, ProtocolError, RequestId,
    ServerMessage, SourceSelector,
};

use crate::{
    batch::BatchActionExecutor,
    desktop::Desktop,
    dispatch::lease_error,
    observe::{CapturedObservation, capture_observation, validate_region_shape},
    server::ServiceState,
    verification::{VerificationPlan, failed_verification, validate_predicate_shape},
};

const POST_ACTION_FRAME_TIMEOUT: Duration = Duration::from_secs(1);
const POST_ACTION_FRAME_POLL_INTERVAL: Duration = Duration::from_millis(20);
const POST_ACTION_FRAME_QUIET_PERIOD: Duration = Duration::from_millis(150);

pub(crate) async fn act(
    request_id: RequestId,
    request: ActRequest,
    state: &ServiceState,
    connection_id: ConnectionId,
    ready: Option<oneshot::Sender<()>>,
) -> ServerMessage {
    let mut ready = ReadySignal(ready);
    let ActRequest {
        observation_id,
        actions,
        verification,
    } = request;
    if let Err(error) = validate_action_order(&actions)
        .and_then(|()| actions.iter().try_for_each(validate_action_shape))
    {
        return ServerMessage::Error {
            request_id: Some(request_id),
            error,
        };
    }
    // A batch runs on the desktop its cited observation was taken on. An
    // observation of a desktop that has since been ended is no longer
    // retained, so it fails here as any unknown observation does.
    let (desktop, grounding, referenced_frames) = {
        let controller = state.controller.lock().await;
        let cited = controller
            .observation_desktop(connection_id, observation_id)
            .and_then(|desktop| state.desktops.use_desktop(desktop))
            .zip(
                controller
                    .observation(connection_id, observation_id)
                    .cloned(),
            );
        let Some((desktop, grounding)) = cited else {
            return ServerMessage::Error {
                request_id: Some(request_id),
                error: waldo_action::GroundingFailure::UnknownObservation.protocol_error(),
            };
        };
        let mut referenced_frames = BTreeMap::new();
        for from in actions.iter().filter_map(|action| match action {
            waldo_protocol::Action::Wait {
                predicate: waldo_protocol::Predicate::FrameChanged { from },
                ..
            } => Some(*from),
            _ => None,
        }) {
            let Some(frame) = controller
                .observation_on(connection_id, desktop.id, from)
                .cloned()
            else {
                return ServerMessage::Error {
                    request_id: Some(request_id),
                    error: waldo_action::GroundingFailure::UnknownObservation.protocol_error(),
                };
            };
            referenced_frames.insert(from, frame);
        }
        (desktop, grounding, referenced_frames)
    };
    // A wait on an element is refused before anything runs where the desktop
    // could never measure it, rather than after the actions before it.
    let waits_on_element = actions.iter().any(|action| {
        matches!(
            action,
            waldo_protocol::Action::Wait {
                predicate: waldo_protocol::Predicate::ElementExists { .. }
                    | waldo_protocol::Predicate::ElementState { .. },
                ..
            }
        )
    });
    if waits_on_element
        && let Err(error) =
            crate::verification::require_accessibility_backend(&desktop, "an element wait")
    {
        return ServerMessage::Error {
            request_id: Some(request_id),
            error,
        };
    }
    let result_source = actions
        .iter()
        .rev()
        .find_map(|action| match action {
            waldo_protocol::Action::Capture { source } => Some(source.clone()),
            _ => None,
        })
        .unwrap_or_else(|| grounding.source.clone());
    let verification = match VerificationPlan::prepare(
        verification,
        &result_source,
        grounding.include_accessibility,
        state,
        &desktop,
        connection_id,
    )
    .await
    {
        Ok(verification) => verification,
        Err(error) => {
            return ServerMessage::Error {
                request_id: Some(request_id),
                error,
            };
        }
    };
    state.cleanup_expired_lease().await;
    let authority = {
        let mut controller = state.controller.lock().await;
        match controller.begin_execution(desktop.id, connection_id, state.elapsed()) {
            Ok(authority) => authority,
            Err(error) => return lease_error(request_id, error),
        }
    };
    ready.signal();
    let inspector = Arc::clone(&desktop.inspector);
    let validation_actions = actions.clone();
    let validation_grounding = grounding.clone();
    let checked = tokio::task::spawn_blocking(move || {
        let include_windows = validation_actions.iter().any(|action| {
            matches!(
                action,
                waldo_protocol::Action::Window { .. } | waldo_protocol::Action::Workspace { .. }
            )
        }) || matches!(
            &validation_grounding.source,
            waldo_protocol::SourceSelector::Window { .. }
        );
        let snapshot = inspector
            .inspect(include_windows)
            .map_err(|error| ProtocolError::backend_failure(error.to_string(), true))?;
        validate_grounding(
            &validation_grounding,
            &snapshot.outputs,
            &snapshot.windows,
            &snapshot.workspaces,
            snapshot.focused_window.as_ref(),
            &validation_actions,
        )
        .map_err(|failure| failure.protocol_error())
    })
    .await;
    match checked {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            state
                .abort_execution(connection_id, authority.acquired_lease())
                .await;
            return ServerMessage::Error {
                request_id: Some(request_id),
                error,
            };
        }
        Err(error) => {
            state
                .abort_execution(connection_id, authority.acquired_lease())
                .await;
            return error_response(request_id, ErrorCode::Internal, &error.to_string(), true);
        }
    };
    let session = authority.session();
    let cancellation = authority.cancellation().clone();
    let expect_visual_change = actions_expect_visual_change(&actions);
    let executor = Arc::clone(&desktop.executor);
    let batch_executor = BatchActionExecutor::new(
        executor,
        Arc::clone(&desktop.inspector),
        Arc::clone(&desktop.capturer),
        desktop.accessibility.as_ref().map(Arc::clone),
        grounding.clone(),
        referenced_frames,
    );
    let execution = tokio::task::spawn_blocking(move || {
        execute_batch(&batch_executor, &actions, &cancellation)
    })
    .await;
    let execution = match execution {
        Ok(execution) => execution,
        Err(error) => {
            state.finish_execution(connection_id).await;
            return error_response(request_id, ErrorCode::Internal, &error.to_string(), true);
        }
    };
    let (
        observation,
        frame_state,
        frames_compared,
        settle_deadline_reached,
        mut completion_error,
        mut stop_reason,
    ) = match capture_post_action_observation(
        result_source,
        &grounding,
        expect_visual_change,
        state,
        &desktop,
        connection_id,
    )
    .await
    {
        Ok(post_action) => (
            Some(post_action.captured),
            post_action.frame_state,
            post_action.frames_compared,
            post_action.settle_deadline_reached,
            None,
            execution.stop_reason,
        ),
        Err(error) => (
            None,
            ApplicationFrameState::Unchanged,
            0,
            false,
            Some(error),
            if execution.stop_reason == waldo_protocol::StopReason::Completed {
                waldo_protocol::StopReason::ExecutionFailed
            } else {
                execution.stop_reason
            },
        ),
    };
    let verification_results = if let Some(captured) = &observation {
        match verification.evaluate(captured, &desktop).await {
            Ok(results) => results,
            Err(error) => {
                // A batch that already stopped keeps its own stop reason, but
                // the verification failure is still reported beside it.
                if stop_reason == waldo_protocol::StopReason::Completed {
                    stop_reason = waldo_protocol::StopReason::VerificationFailed;
                }
                completion_error = Some(error);
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };
    let observation = observation.map(|captured| captured.observation);
    let verification_agreement = evidence_agreement(&verification_results);
    let application_outcome = application_outcome(
        stop_reason,
        frame_state,
        settle_deadline_reached,
        &verification_results,
    );
    if application_outcome == ApplicationOutcome::Failed
        && stop_reason == waldo_protocol::StopReason::Completed
    {
        stop_reason = waldo_protocol::StopReason::VerificationFailed;
        completion_error = Some(failed_verification());
    }
    state.finish_execution(connection_id).await;

    ServerMessage::Acted {
        request_id,
        result: ActResult {
            driving_session: session.id(),
            receipts: execution.receipts,
            first_not_executed: execution.first_not_executed,
            stop_reason,
            observation,
            completion_error,
            verification: verification_results,
            application_outcome,
            completion_evidence: CompletionEvidence {
                frame_state,
                frames_compared: Some(frames_compared),
                settle_deadline_reached,
                verification_agreement,
            },
        },
    }
}

/// Observes `source` after a batch, sampling until the application's frame
/// settles when a visual change is expected. Only frames of the returned
/// source can serve as its baseline, and `frames_compared` counts the frames
/// that had one. The grounding determines whether to read accessibility
/// state.
async fn capture_post_action_observation(
    source: waldo_protocol::SourceSelector,
    grounding: &ObservationGrounding,
    expect_visual_change: bool,
    state: &ServiceState,
    desktop: &Desktop,
    connection_id: ConnectionId,
) -> Result<PostActionObservation, ProtocolError> {
    let include_accessibility = grounding.include_accessibility;
    let mut previous = (source == grounding.source).then_some((
        grounding.frame_fingerprint,
        grounding.application_frame_fingerprint,
    ));
    let deadline = Instant::now() + POST_ACTION_FRAME_TIMEOUT;
    let mut last_change = Instant::now();
    let mut composite_changed = false;
    let mut application_changed = false;
    let mut frames_compared = 0;
    loop {
        let captured = capture_observation(
            source.clone(),
            include_accessibility,
            state,
            desktop,
            connection_id,
        )
        .await?;
        if !expect_visual_change {
            return Ok(PostActionObservation {
                captured,
                frame_state: ApplicationFrameState::Unchanged,
                frames_compared,
                settle_deadline_reached: false,
            });
        }
        let now = Instant::now();
        let frame = captured.frame_fingerprint;
        let application_frame = captured.application_frame_fingerprint;
        if let Some((previous_frame, previous_application_frame)) =
            previous.replace((frame, application_frame))
        {
            frames_compared += 1;
            composite_changed |= frame != previous_frame;
            if application_frame != previous_application_frame {
                last_change = now;
                application_changed = true;
            }
        }
        if application_changed && now.duration_since(last_change) >= POST_ACTION_FRAME_QUIET_PERIOD
        {
            return Ok(PostActionObservation {
                captured,
                frame_state: ApplicationFrameState::Settled,
                frames_compared,
                settle_deadline_reached: false,
            });
        }
        if now >= deadline {
            return Ok(PostActionObservation {
                captured,
                frame_state: if application_changed {
                    ApplicationFrameState::Changing
                } else if composite_changed {
                    ApplicationFrameState::CursorOnly
                } else {
                    ApplicationFrameState::Unchanged
                },
                frames_compared,
                settle_deadline_reached: true,
            });
        }
        tokio::time::sleep(POST_ACTION_FRAME_POLL_INTERVAL).await;
    }
}

struct PostActionObservation {
    captured: CapturedObservation,
    frame_state: ApplicationFrameState,
    frames_compared: u32,
    settle_deadline_reached: bool,
}

fn evidence_agreement(results: &[bool]) -> EvidenceAgreement {
    match results.first() {
        None => EvidenceAgreement::NotEvaluated,
        Some(first) if results.iter().all(|result| result == first) => EvidenceAgreement::Agreed,
        Some(_) => EvidenceAgreement::Contradictory,
    }
}

fn application_outcome(
    stop_reason: waldo_protocol::StopReason,
    frame_state: ApplicationFrameState,
    settle_deadline_reached: bool,
    verification: &[bool],
) -> ApplicationOutcome {
    if stop_reason != waldo_protocol::StopReason::Completed {
        return ApplicationOutcome::Inconclusive;
    }
    if settle_deadline_reached && frame_state == ApplicationFrameState::Changing {
        return ApplicationOutcome::Inconclusive;
    }
    match verification.first() {
        None => ApplicationOutcome::Inconclusive,
        Some(true) if verification.iter().all(|result| *result) => ApplicationOutcome::Completed,
        Some(false) if verification.iter().all(|result| !*result) => ApplicationOutcome::Failed,
        Some(_) => ApplicationOutcome::Inconclusive,
    }
}

/// Whether an action drives the pointer, and so depends on visual
/// coordinates and moves the cursor.
fn is_pointer_action(action: &waldo_protocol::Action) -> bool {
    matches!(
        action,
        waldo_protocol::Action::PointerMoveAbsolute { .. }
            | waldo_protocol::Action::PointerMoveRelative { .. }
            | waldo_protocol::Action::PointerButton { .. }
            | waldo_protocol::Action::PointerClick { .. }
            | waldo_protocol::Action::PointerDrag { .. }
            | waldo_protocol::Action::PointerPath { .. }
            | waldo_protocol::Action::Scroll { .. }
    )
}

fn actions_expect_visual_change(actions: &[waldo_protocol::Action]) -> bool {
    actions.iter().any(|action| {
        is_pointer_action(action)
            || matches!(
                action,
                waldo_protocol::Action::Key { .. }
                    | waldo_protocol::Action::KeyChord { .. }
                    | waldo_protocol::Action::Text { .. }
                    | waldo_protocol::Action::Accessibility { .. }
                    | waldo_protocol::Action::Window { .. }
                    | waldo_protocol::Action::Workspace { .. }
            )
    })
}

struct ReadySignal(Option<oneshot::Sender<()>>);

impl ReadySignal {
    fn signal(&mut self) {
        if let Some(sender) = self.0.take() {
            let _ = sender.send(());
        }
    }
}

impl Drop for ReadySignal {
    fn drop(&mut self) {
        self.signal();
    }
}

fn error_response(
    request_id: RequestId,
    code: ErrorCode,
    message: &str,
    retryable: bool,
) -> ServerMessage {
    ServerMessage::Error {
        request_id: Some(request_id),
        error: ProtocolError {
            code,
            message: message.into(),
            retryable,
        },
    }
}

/// Checks request arguments without starting a lease or consulting desktop state.
fn validate_action_shape(action: &Action) -> Result<(), ProtocolError> {
    match action {
        Action::Wait {
            timeout_ms,
            predicate,
        } => {
            if *timeout_ms > MAX_ACTION_DURATION_MS {
                return Err(ProtocolError::invalid_request(format!(
                    "wait timeout must be at most {MAX_ACTION_DURATION_MS} milliseconds"
                )));
            }
            validate_predicate_shape(predicate)
        }
        Action::Capture {
            source: SourceSelector::Region { region, .. },
        } => validate_region_shape(*region),
        _ => {
            waldo_virtual_pointer::validate_action_shape(action)?;
            waldo_virtual_keyboard::validate_action_shape(action)?;
            waldo_niri::validate_action_shape(action)?;
            waldo_accessibility::validate_action_shape(action)?;
            waldo_clipboard::validate_action_shape(action)
        }
    }
}

fn validate_action_order(actions: &[waldo_protocol::Action]) -> Result<(), ProtocolError> {
    let mut waited = false;
    for action in actions {
        if matches!(action, waldo_protocol::Action::Wait { .. }) {
            waited = true;
        } else if waited && is_pointer_action(action) {
            return Err(ProtocolError {
                retryable: true,
                ..ProtocolError::invalid_request(
                    "a pointer action cannot follow a wait in the same batch; observe again before replanning visual coordinates",
                )
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use waldo_protocol::{
        Action, ApplicationFrameState, ApplicationOutcome, LogicalPoint, Predicate, StopReason,
        WindowId,
    };

    use super::{actions_expect_visual_change, application_outcome, validate_action_order};

    #[test]
    fn a_changing_application_at_the_settle_deadline_is_inconclusive() {
        assert_eq!(
            application_outcome(
                StopReason::Completed,
                ApplicationFrameState::Changing,
                true,
                &[true, true]
            ),
            ApplicationOutcome::Inconclusive
        );
        assert_eq!(
            application_outcome(
                StopReason::Completed,
                ApplicationFrameState::Changing,
                true,
                &[false, false]
            ),
            ApplicationOutcome::Inconclusive
        );
        assert_eq!(
            application_outcome(
                StopReason::Completed,
                ApplicationFrameState::Changing,
                true,
                &[]
            ),
            ApplicationOutcome::Inconclusive
        );
    }

    #[test]
    fn pointer_motion_waits_for_its_cursor_frame() {
        assert!(actions_expect_visual_change(&[
            Action::PointerMoveAbsolute {
                position: LogicalPoint { x: 10.0, y: 20.0 },
            },
        ]));
    }

    #[test]
    fn visual_coordinates_cannot_cross_a_wait_boundary() {
        let actions = [
            Action::Wait {
                predicate: Predicate::FocusedWindow {
                    window_id: WindowId("7".into()),
                },
                timeout_ms: 100,
            },
            Action::PointerMoveAbsolute {
                position: LogicalPoint { x: 10.0, y: 20.0 },
            },
        ];

        assert!(validate_action_order(&actions).is_err());
        assert!(validate_action_order(&actions[..1]).is_ok());
    }
}
