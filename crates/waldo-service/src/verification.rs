use std::{collections::BTreeMap, fs, io, path::Path, sync::Arc};

use waldo_controller::{
    ExecutionToken, FramePixels, OBSERVATIONS_WITH_PIXELS, ObservationGrounding,
};
use waldo_niri::NiriSnapshot;
use waldo_protocol::{
    AccessibilityNode, ConnectionId, ElementHandle, ErrorCode, Observation, ObservationId,
    Predicate, ProtocolError, SourceSelector, WindowId,
};

use crate::{
    caret::{Watched, changed_beyond_caret},
    desktop::Desktop,
    observe::{CapturedObservation, capture_frame},
    server::ServiceState,
};

/// Predicates validated before mutation with any retained frame evidence attached.
pub(crate) struct VerificationPlan {
    predicates: Vec<Predicate>,
    prior_frames: BTreeMap<ObservationId, PriorFrame>,
}

/// The frame of an observation a frame-change predicate compares with.
struct PriorFrame {
    application_frame_fingerprint: u64,
    application_pixels: FramePixels,
}

/// What the predicates measured.
#[derive(Default)]
pub(crate) struct Measured {
    /// Each predicate's result, in the order declared.
    pub(crate) results: Vec<bool>,
    /// Whether a frame change was measured false for a cursor that blinks
    /// where the earlier frame shows none, and so may have come there.
    pub(crate) unplaced_blink: bool,
}

impl VerificationPlan {
    /// Checks every predicate against the observation the batch will return:
    /// `result_source` is what that observation captures, and
    /// `include_accessibility` whether it carries semantic evidence.
    pub(crate) async fn prepare(
        predicates: Vec<Predicate>,
        result_source: &SourceSelector,
        include_accessibility: bool,
        state: &ServiceState,
        desktop: &Desktop,
        connection_id: ConnectionId,
    ) -> Result<Self, ProtocolError> {
        let controller = state.controller.lock().await;
        let mut prior_frames = BTreeMap::new();
        for predicate in &predicates {
            validate_predicate_shape(predicate)?;
            match predicate {
                Predicate::FrameChanged { from } => {
                    let grounding = controller
                        .observation_on(connection_id, desktop.id, *from)
                        .ok_or_else(|| ProtocolError {
                            code: ErrorCode::StaleObservation,
                            message: format!(
                                "verification observation {} is not retained for this connection on the batch's desktop",
                                from.get()
                            ),
                            retryable: true,
                        })?;
                    if &grounding.source != result_source {
                        return Err(ProtocolError::invalid_request(
                            "frame-change verification must compare the source the batch's resulting observation captures",
                        ));
                    }
                    prior_frames.insert(
                        *from,
                        PriorFrame {
                            application_frame_fingerprint: grounding.application_frame_fingerprint,
                            application_pixels: frame_change_pixels(grounding, *from)?.clone(),
                        },
                    );
                }
                Predicate::ElementExists { .. } | Predicate::ElementState { .. } => {
                    if !include_accessibility {
                        return Err(ProtocolError::invalid_request(
                            "element verification needs accessibility evidence; act on an observation made with include_accessibility",
                        ));
                    }
                    // Refused before anything runs: the batch's resulting
                    // observation could carry no semantics to measure.
                    require_accessibility_backend(desktop, "element verification")?;
                }
                Predicate::ProcessExited { .. }
                | Predicate::WindowExists { .. }
                | Predicate::FocusedWindow { .. } => {}
            }
        }
        drop(controller);
        Ok(Self {
            predicates,
            prior_frames,
        })
    }

    /// Measures every predicate against `captured`, or answers `cancelled`
    /// where `cancellation` interrupts a frame comparison. Where `captured`
    /// differs from an earlier frame as a block cursor's blink would make it,
    /// its source is captured for up to a second more to see which it is.
    pub(crate) async fn evaluate(
        &self,
        captured: &CapturedObservation,
        desktop: &Desktop,
        cancellation: &ExecutionToken,
    ) -> Result<Measured, ProtocolError> {
        if self.predicates.is_empty() {
            return Ok(Measured::default());
        }
        let needs_semantics = self.predicates.iter().any(|predicate| {
            matches!(
                predicate,
                Predicate::ElementExists { .. } | Predicate::ElementState { .. }
            )
        });
        if needs_semantics {
            require_semantic_evidence(&captured.observation)?;
        }
        let needs_windows = self.predicates.iter().any(|predicate| {
            matches!(
                predicate,
                Predicate::WindowExists { .. } | Predicate::FocusedWindow { .. }
            )
        });
        let snapshot = if needs_windows {
            let inspector = Arc::clone(&desktop.inspector);
            Some(
                tokio::task::spawn_blocking(move || inspector.inspect(true))
                    .await
                    .map_err(|error| verification_backend(error.to_string()))?
                    .map_err(|error| verification_backend(error.to_string()))?,
            )
        } else {
            None
        };
        let windows = || {
            snapshot
                .as_ref()
                .expect("window predicates requested an inspection")
        };

        let mut frames_changed = BTreeMap::new();
        let mut unplaced_blink = false;
        for (from, prior) in &self.prior_frames {
            let changed =
                if prior.application_frame_fingerprint == captured.application_frame_fingerprint {
                    false
                } else {
                    let (earlier, later, scale, token) = (
                        prior.application_pixels.png(),
                        Arc::clone(&captured.application_png),
                        captured.observation.coordinates.scale,
                        cancellation.clone(),
                    );
                    let source = captured.observation.source.clone();
                    let inspector = Arc::clone(&desktop.inspector);
                    let capturer = Arc::clone(&desktop.capturer);
                    let watched = tokio::task::spawn_blocking(move || {
                        changed_beyond_caret(
                            &earlier,
                            &later,
                            scale,
                            || token.is_cancelled(),
                            || {
                                capture_frame(
                                    &source,
                                    inspector.as_ref(),
                                    capturer.as_ref(),
                                    false,
                                    Some(&token),
                                )
                                .map(|frame| frame.application_png)
                            },
                        )
                    })
                    .await
                    .map_err(|error| verification_backend(error.to_string()))??
                    .ok_or_else(|| {
                        ProtocolError::cancelled("a Stop interrupted the frame comparison")
                    })?;
                    unplaced_blink |= watched == Watched::UnplacedBlink;
                    watched == Watched::Change
                };
            frames_changed.insert(*from, changed);
        }

        let results = self
            .predicates
            .iter()
            .map(|predicate| match predicate {
                Predicate::FrameChanged { from } => {
                    Ok(frames_changed.get(from).copied().unwrap_or(false))
                }
                Predicate::WindowExists { window_id } => Ok(window_exists(windows(), window_id)),
                Predicate::FocusedWindow { window_id } => Ok(window_focused(windows(), window_id)),
                Predicate::ProcessExited { pid } => process_exited(*pid),
                Predicate::ElementExists { element } => {
                    Ok(observed_element(captured, element)?.is_some())
                }
                Predicate::ElementState {
                    element,
                    state,
                    present,
                } => Ok(observed_element(captured, element)?.is_some_and(|node| {
                    node.states.iter().any(|actual| actual == state) == *present
                })),
            })
            .collect::<Result<_, ProtocolError>>()?;
        Ok(Measured {
            results,
            unplaced_blink,
        })
    }
}

/// The pixels of the observation `from` that a frame-change predicate
/// compares with, refusing one too old to keep them: a fingerprint alone
/// would count a text caret's blink as a change.
pub(crate) fn frame_change_pixels(
    grounding: &ObservationGrounding,
    from: ObservationId,
) -> Result<&FramePixels, ProtocolError> {
    grounding
        .application_pixels
        .as_ref()
        .ok_or_else(|| ProtocolError {
            code: ErrorCode::StaleObservation,
            message: format!(
                "observation {} is too old to compare frames with: only your {OBSERVATIONS_WITH_PIXELS} newest observations keep their pixels; observe again and compare with that",
                from.get()
            ),
            retryable: true,
        })
}

/// Refuses element predicates, used for `purpose`, on a desktop with no accessibility
/// backend, which could never measure them.
pub(crate) fn require_accessibility_backend(
    desktop: &Desktop,
    purpose: &str,
) -> Result<(), ProtocolError> {
    if desktop.accessibility.is_some() {
        return Ok(());
    }
    Err(ProtocolError::unsupported_capability(format!(
        "{purpose} needs accessibility evidence, which this desktop cannot give: {}",
        crate::observe::no_backend_limitation(desktop)
    )))
}

/// Refuses to measure element predicates on an observation that carries no
/// semantics, saying why it carries none.
fn require_semantic_evidence(observation: &Observation) -> Result<(), ProtocolError> {
    if observation.accessibility_available {
        return Ok(());
    }
    Err(ProtocolError::backend_failure(
        format!(
            "element verification could not be measured: {}",
            observation
                .accessibility_limitation
                .as_deref()
                .unwrap_or("the resulting observation has no accessibility evidence")
        ),
        true,
    ))
}

/// The resulting observation's node for `element`; absence counts only when
/// the snapshot covered the whole tree, since a cut-short tree may have
/// omitted it.
fn observed_element<'a>(
    captured: &'a CapturedObservation,
    element: &ElementHandle,
) -> Result<Option<&'a AccessibilityNode>, ProtocolError> {
    let node = captured
        .observation
        .accessibility
        .iter()
        .find(|node| &node.handle == element);
    if node.is_none() && !captured.accessibility_complete {
        return Err(verification_backend(format!(
            "element {} is unmeasurable: the accessibility tree was cut short before it",
            element.0
        )));
    }
    Ok(node)
}

/// The predicate semantics waits and post-action verification share; each
/// acquires its own evidence.
pub(crate) fn window_exists(snapshot: &NiriSnapshot, window_id: &WindowId) -> bool {
    snapshot
        .windows
        .iter()
        .any(|window| &window.id == window_id)
}

pub(crate) fn window_focused(snapshot: &NiriSnapshot, window_id: &WindowId) -> bool {
    snapshot.focused_window.as_ref() == Some(window_id)
}

pub(crate) fn process_exited(pid: u32) -> Result<bool, ProtocolError> {
    validate_pid(pid)?;
    process_directory_absent(Path::new("/proc"), pid)
}

/// A PID's directory missing from a readable process filesystem means the
/// process exited; any other failure to inspect it measures nothing.
fn process_directory_absent(proc_root: &Path, pid: u32) -> Result<bool, ProtocolError> {
    fs::metadata(proc_root).map_err(|error| {
        verification_backend(format!(
            "cannot inspect {} for process {pid}: {error}",
            proc_root.display()
        ))
    })?;
    match fs::metadata(proc_root.join(pid.to_string())) {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(verification_backend(format!(
            "cannot inspect process {pid}: {error}"
        ))),
    }
}

pub(crate) fn validate_predicate_shape(predicate: &Predicate) -> Result<(), ProtocolError> {
    match predicate {
        Predicate::ElementState { state, .. } => waldo_accessibility::require_known_state(state),
        Predicate::ProcessExited { pid } => validate_pid(*pid),
        _ => Ok(()),
    }
}

fn validate_pid(pid: u32) -> Result<(), ProtocolError> {
    if pid == 0 {
        return Err(ProtocolError::invalid_request(
            "a process predicate requires a non-zero PID",
        ));
    }
    Ok(())
}

pub(crate) fn failed_verification() -> ProtocolError {
    ProtocolError {
        code: ErrorCode::VerificationFailed,
        message: "one or more post-action verification predicates were false".into(),
        retryable: true,
    }
}

fn verification_backend(message: String) -> ProtocolError {
    ProtocolError::backend_failure(
        format!("could not inspect post-action verification state: {message}"),
        true,
    )
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use waldo_protocol::{
        AccessibilityNode, CaptureProvenance, CaptureRoute, CoordinateMapping, ElementHandle,
        ErrorCode, FocusState, ImageData, LogicalPoint, LogicalRect, Observation, ObservationId,
        OutputId, OutputTransform, PixelSize, SourceSelector,
    };

    use super::{
        CapturedObservation, observed_element, process_directory_absent, require_semantic_evidence,
    };

    fn node(handle: &str) -> AccessibilityNode {
        AccessibilityNode {
            handle: ElementHandle(handle.into()),
            application: "test".into(),
            window_id: None,
            role: "push button".into(),
            name: None,
            value: None,
            text: None,
            states: Vec::new(),
            bounds: None,
            actions: Vec::new(),
            children: Vec::new(),
        }
    }

    fn captured(nodes: Vec<AccessibilityNode>, complete: bool) -> CapturedObservation {
        let bounds = LogicalRect {
            origin: LogicalPoint { x: 0.0, y: 0.0 },
            width: 10.0,
            height: 10.0,
        };
        let pixels = PixelSize {
            width: 10,
            height: 10,
        };
        CapturedObservation {
            observation: Observation {
                desktop_id: waldo_protocol::DesktopId::from_index(1).unwrap(),
                id: ObservationId::new(1),
                captured_at_unix_ms: 0,
                source: SourceSelector::Output {
                    output_id: OutputId("DP-1".into()),
                },
                stable_output_id: OutputId("DP-1".into()),
                capture: CaptureProvenance {
                    route: CaptureRoute::FullOutput,
                    output_local_bounds: None,
                },
                image: ImageData {
                    mime_type: "image/png".into(),
                    data_base64: String::new(),
                },
                coordinates: CoordinateMapping {
                    source_pixels: pixels,
                    model_image_pixels: pixels,
                    logical_bounds: bounds,
                    scale: 1.0,
                    transform: OutputTransform::Normal,
                },
                focus: FocusState {
                    window_id: None,
                    element: None,
                },
                accessibility: nodes,
                accessibility_available: true,
                accessibility_limitation: None,
                continuation: None,
            },
            application_frame_fingerprint: 0,
            application_png: std::sync::Arc::from(&b""[..]),
            accessibility_complete: complete,
        }
    }

    #[test]
    fn an_element_missing_from_a_cut_short_tree_is_unmeasurable() {
        let missing = ElementHandle("missing".into());
        let error = observed_element(&captured(vec![node("present")], false), &missing)
            .expect_err("absence from a cut-short tree proves nothing");
        assert_eq!(error.code, ErrorCode::BackendFailure);
        assert!(error.message.contains("missing"), "{}", error.message);

        assert!(
            observed_element(&captured(vec![node("present")], true), &missing)
                .unwrap()
                .is_none()
        );
        assert!(
            observed_element(
                &captured(vec![node("present")], false),
                &ElementHandle("present".into())
            )
            .unwrap()
            .is_some()
        );
    }

    #[test]
    fn a_tree_that_was_not_found_is_no_evidence_rather_than_a_cut_short_tree() {
        let (nodes, focused, available, complete, limitation) =
            crate::observe::snapshot_evidence(waldo_accessibility::AccessibilitySnapshot {
                nodes: Vec::new(),
                focused: None,
                coverage: waldo_accessibility::TreeCoverage::NotFound,
                limitations: vec![
                    "the window's accessibility tree was not found: no accessible application belongs to process 42, which serves the window".into(),
                ],
            });
        let mut not_found = captured(nodes, complete);
        not_found.observation.focus.element = focused;
        not_found.observation.accessibility_available = available;
        not_found.observation.accessibility_limitation = limitation;

        let error = require_semantic_evidence(&not_found.observation)
            .expect_err("no tree measures no element");
        assert_eq!(error.code, ErrorCode::BackendFailure);
        assert!(
            error.message.contains("tree was not found"),
            "{}",
            error.message
        );
        assert!(!error.message.contains("cut short"), "{}", error.message);

        let cut_short = captured(vec![node("present")], false);
        assert!(require_semantic_evidence(&cut_short.observation).is_ok());
    }

    #[test]
    fn a_process_filesystem_that_cannot_be_read_is_not_an_exit() {
        let error = process_directory_absent(Path::new("/nonexistent-waldo-proc"), 1)
            .expect_err("a missing process filesystem measures nothing");
        assert_eq!(error.code, ErrorCode::BackendFailure);

        assert!(!process_directory_absent(Path::new("/proc"), std::process::id()).unwrap());
        assert!(process_directory_absent(Path::new("/proc"), u32::MAX).unwrap());
    }
}
