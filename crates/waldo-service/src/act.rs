use std::{collections::BTreeMap, sync::Arc, time::Instant};

use tokio::sync::oneshot;
use waldo_action::{execute_batch, validate_grounding};
use waldo_controller::{ExecutionToken, FramePixels, ObservationGrounding};
use waldo_protocol::{
    ActRequest, ActResult, Action, ApplicationFrameState, ApplicationOutcome, CompletionEvidence,
    ConnectionId, ErrorCode, EvidenceAgreement, MAX_ACTION_DURATION_MS, ProtocolError, RequestId,
    ServerMessage, SourceSelector, StopReason,
};

use crate::{
    batch::BatchActionExecutor,
    caret::{Difference, difference},
    desktop::Desktop,
    dispatch::lease_error,
    observe::{
        CapturedObservation, SampledFrame, Semantics, record_sampled_frame, sample_frame,
        validate_region_shape,
    },
    server::ServiceState,
    settle::{FrameSettling, Next, SETTLE_POLL_INTERVAL},
    verification::{VerificationPlan, failed_verification, validate_predicate_shape},
};

/// What a result says ahead of what an earlier lease left undone.
pub(crate) const LAPSED_LEASE_LEFT: &str = "an earlier driving lease on this desktop lapsed or lost its connection, and its clean-up left something unrestored: ";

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
            if let Err(error) = crate::verification::frame_change_pixels(&frame, from) {
                return ServerMessage::Error {
                    request_id: Some(request_id),
                    error,
                };
            }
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
    )
    .sending(&actions);
    let execution_token = cancellation.clone();
    let execution = tokio::task::spawn_blocking(move || {
        execute_batch(&batch_executor, &actions, &execution_token)
    })
    .await;
    let execution = match execution {
        Ok(execution) => execution,
        Err(error) => {
            state.finish_execution(connection_id).await;
            return error_response(request_id, ErrorCode::Internal, &error.to_string(), true);
        }
    };
    // A dispatch refusal still gets a fresh observation. A timed-out wait
    // retains frame evidence about the actions it followed.
    let settle_frames = expect_visual_change
        && matches!(
            execution.stop_reason,
            StopReason::Completed | StopReason::WaitFailed
        );
    let PostActionObservation {
        captured,
        mut frame_state,
        frames_compared,
        settle_deadline_reached,
        mut completion_error,
    } = capture_post_action_observation(
        result_source,
        &grounding,
        settle_frames,
        state,
        &desktop,
        connection_id,
        &cancellation,
    )
    .await;
    let mut stop_reason = execution.stop_reason;
    if completion_error.is_some() && stop_reason == StopReason::Completed {
        stop_reason = StopReason::ExecutionFailed;
    }
    let mut verification_results = Vec::new();
    // Whether a cursor blinks where an earlier frame shows none, and so may
    // have come there: the evidence then settles nothing.
    let mut unplaced_blink = false;
    if let Some(captured) = &captured
        && !cancellation.is_cancelled()
    {
        match verification
            .evaluate(captured, &desktop, &cancellation)
            .await
        {
            Ok(measured) => {
                verification_results = measured.results;
                unplaced_blink = measured.unplaced_blink;
                // The frame state speaks of the frames sampled, where any
                // were compared.
                if unplaced_blink && frames_compared > 0 {
                    frame_state = ApplicationFrameState::Changing;
                }
            }
            // The Stop that interrupted it is reported as the batch's own.
            Err(error) if error.code == ErrorCode::Cancelled => {}
            Err(error) => {
                // A batch that already stopped keeps its own stop reason, but
                // the verification failure is still reported beside it.
                if stop_reason == StopReason::Completed {
                    stop_reason = StopReason::VerificationFailed;
                }
                completion_error = Some(error);
            }
        }
    }

    // Taken while the batch still holds the desktop, so no other driver can
    // take it first, and only for a batch that ran: one refused before its
    // first action answers with an error that cannot carry it, and leaves it
    // for the next.
    let previous_lease_limitation = state
        .controller
        .lock()
        .await
        .take_lapse_report(desktop.id)
        .map(|left| format!("{LAPSED_LEASE_LEFT}{left}"));
    // Stop can mark this token until the controller removes the active batch.
    // Finish only after all backend calls have returned, then read its final state.
    state.finish_execution(connection_id).await;
    if cancellation.is_cancelled() {
        stop_reason = StopReason::Cancelled;
    }
    let final_wait_held = execution
        .receipts
        .last()
        .is_some_and(|receipt| receipt.predicate_result == Some(true));
    let insufficient_frame_evidence = unplaced_blink
        || frame_state == ApplicationFrameState::Changing
        || (expect_visual_change && frames_compared == 0);
    let application_outcome = application_outcome(
        stop_reason,
        insufficient_frame_evidence,
        final_wait_held,
        &verification_results,
    );
    if application_outcome == ApplicationOutcome::Failed {
        stop_reason = StopReason::VerificationFailed;
        completion_error = Some(failed_verification());
    }

    ServerMessage::Acted {
        request_id,
        result: ActResult {
            driving_session: session.id(),
            receipts: execution.receipts,
            first_not_executed: execution.first_not_executed,
            stop_reason,
            observation: captured.map(|captured| captured.observation),
            completion_error,
            application_outcome,
            completion_evidence: CompletionEvidence {
                frame_state,
                frames_compared: Some(frames_compared),
                settle_deadline_reached,
                verification_agreement: evidence_agreement(&verification_results),
            },
            verification: verification_results,
            previous_lease_limitation,
        },
    }
}

/// Observes `source` after a batch, sampling until the application's frame
/// settles or its sampling window closes, when a visual change is expected. Only frames of the returned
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
    cancellation: &ExecutionToken,
) -> PostActionObservation {
    let baseline = (source == grounding.source).then_some((
        grounding.frame_fingerprint,
        grounding.application_frame_fingerprint,
    ));
    let mut settling = FrameSettling::new(Instant::now(), baseline);
    // The pixels of the frame before each sample, where they are kept: the
    // cited observation's for the first sample of its source, then each
    // sample's own.
    let mut previous_pixels = baseline
        .and(grounding.application_pixels.as_ref())
        .map(FramePixels::png);
    let mut last_frame: Option<SampledFrame> = None;
    let mut completion_error = None;
    // Frames are sampled bare; accessibility state is read once, for the
    // frame that is returned, so an application that stopped answering holds
    // up the result once rather than at every sample.
    while !cancellation.is_cancelled() {
        let sample = sample_frame(
            &source,
            grounding.include_accessibility,
            desktop,
            Some(cancellation),
        )
        .await;
        let cancelled = cancellation.is_cancelled();
        let sampled = match sample {
            Ok(sampled) if !cancelled => sampled,
            Ok(_) => break,
            Err(error) => {
                if !cancelled {
                    last_frame = None;
                }
                if error.code != ErrorCode::Cancelled {
                    completion_error = Some(error);
                }
                break;
            }
        };
        let frame = (
            sampled.frame_fingerprint,
            sampled.application_frame_fingerprint(),
        );
        let duration = sampled.duration;
        // A text caret blinks while the text holds still; only frames whose
        // application pixels differ from the frame before are decoded to
        // tell which.
        let differs = settling
            .previous_application_frame()
            .is_some_and(|previous| previous != frame.1);
        let pixels = match previous_pixels.take() {
            Some(previous) if expect_visual_change && differs => {
                let current = sampled.application_png();
                let Some(measured) =
                    compare(previous, current, sampled.scale(), cancellation).await
                else {
                    break;
                };
                Some(measured)
            }
            // Where the cited observation's pixels are no longer kept, its
            // fingerprint alone is compared. A caret that has blinked since
            // then counts as a change: that something differs is all the
            // fingerprints show, and it is said rather than hidden.
            _ => None,
        };
        previous_pixels = Some(sampled.application_png());
        last_frame = Some(sampled);
        if !expect_visual_change
            || settling.observe(Instant::now(), duration, frame, pixels) == Next::Stop
        {
            break;
        }
        tokio::time::sleep(SETTLE_POLL_INTERVAL).await;
    }
    let captured = match last_frame {
        Some(sampled) => match record_sampled_frame(
            source,
            sampled,
            Semantics::of(grounding),
            state,
            desktop,
            connection_id,
            Some(cancellation),
        )
        .await
        {
            Ok(captured) => Some(captured),
            Err(error) => {
                if error.code != ErrorCode::Cancelled {
                    completion_error = Some(error);
                }
                None
            }
        },
        None => None,
    };
    PostActionObservation {
        captured,
        frame_state: settling.frame_state,
        frames_compared: settling.frames_compared,
        settle_deadline_reached: settling.deadline_reached,
        completion_error,
    }
}

/// How the application pixels of two frames captured at `scale` differ, or
/// `None` where a Stop came before that was known: an interrupted comparison
/// says nothing of the frame, and must not be taken for a change.
async fn compare(
    previous: Arc<[u8]>,
    current: Arc<[u8]>,
    scale: f64,
    cancellation: &ExecutionToken,
) -> Option<Difference> {
    let token = cancellation.clone();
    let measured = tokio::task::spawn_blocking(move || {
        difference(&previous, &current, scale, || token.is_cancelled())
    })
    .await;
    if cancellation.is_cancelled() {
        return None;
    }
    // A comparison that failed counts as a change.
    Some(measured.ok().flatten().unwrap_or(Difference::Wider))
}

struct PostActionObservation {
    captured: Option<CapturedObservation>,
    frame_state: ApplicationFrameState,
    frames_compared: u32,
    settle_deadline_reached: bool,
    completion_error: Option<ProtocolError>,
}

fn evidence_agreement(results: &[bool]) -> EvidenceAgreement {
    match results.first() {
        None => EvidenceAgreement::NotEvaluated,
        Some(first) if results.iter().all(|result| result == first) => EvidenceAgreement::Agreed,
        Some(_) => EvidenceAgreement::Contradictory,
    }
}

fn application_outcome(
    stop_reason: StopReason,
    insufficient_frame_evidence: bool,
    final_wait_held: bool,
    verification: &[bool],
) -> ApplicationOutcome {
    if stop_reason != StopReason::Completed || insufficient_frame_evidence {
        return ApplicationOutcome::Inconclusive;
    }
    match verification.first() {
        None if final_wait_held => ApplicationOutcome::Completed,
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
        Action, ApplicationOutcome, LogicalPoint, Predicate, StopReason, WindowId,
    };

    use super::{
        Difference, actions_expect_visual_change, application_outcome, compare,
        validate_action_order,
    };

    #[tokio::test]
    async fn a_comparison_a_stop_interrupts_is_not_taken_for_a_change() {
        let token = &waldo_controller::test_batch::token();
        let frames = || (b"before".as_slice().into(), b"after".as_slice().into());

        let (before, after) = frames();
        assert_eq!(
            compare(before, after, 1.0, token).await,
            Some(Difference::Wider)
        );
        token.cancel();
        let (before, after) = frames();
        assert_eq!(compare(before, after, 1.0, token).await, None);
    }

    #[test]
    fn insufficient_frame_evidence_is_inconclusive() {
        assert_eq!(
            application_outcome(StopReason::Completed, true, false, &[true, true]),
            ApplicationOutcome::Inconclusive
        );
        assert_eq!(
            application_outcome(StopReason::Completed, true, false, &[false, false]),
            ApplicationOutcome::Inconclusive
        );
        assert_eq!(
            application_outcome(StopReason::Completed, true, false, &[]),
            ApplicationOutcome::Inconclusive
        );
        assert_eq!(
            application_outcome(StopReason::Completed, true, true, &[]),
            ApplicationOutcome::Inconclusive
        );
    }

    #[test]
    fn explicit_verification_takes_precedence_over_a_successful_wait() {
        assert_eq!(
            application_outcome(StopReason::Completed, false, true, &[false]),
            ApplicationOutcome::Failed
        );
        assert_eq!(
            application_outcome(StopReason::Completed, false, true, &[true, false]),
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
    fn a_pointer_path_is_classified_as_a_visual_change() {
        assert!(actions_expect_visual_change(&[Action::PointerPath {
            points: vec![
                LogicalPoint { x: 10.0, y: 20.0 },
                LogicalPoint { x: 30.0, y: 40.0 },
            ],
            duration_ms: 100,
        }]));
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
