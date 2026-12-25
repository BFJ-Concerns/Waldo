use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use std::hash::{DefaultHasher, Hash, Hasher};
use waldo_accessibility::TreeCoverage;
use waldo_controller::{ExecutionToken, FramePixels, ObservationGrounding};
use waldo_niri::NiriSnapshot;
use waldo_protocol::{
    CaptureProvenance, CaptureRoute, CoordinateMapping, ErrorCode, FocusState, ImageData,
    LogicalPoint, LogicalRect, Observation, ObservationContinuation, ObserveRequest, OutputId,
    OutputState, ProtocolError, RequestId, ServerMessage, SourceSelector, WindowId, WindowState,
};
use waldo_screencopy::{Capture, ScreenCapturer};

use crate::{
    caret::{Watched, changed_beyond_caret},
    desktop::Desktop,
    server::ServiceState,
};

/// Whose elements an observation reads beside its frame.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Semantics<'a> {
    /// No window's.
    Unread,
    /// Those of the window that has focus when the frame is taken.
    Focused,
    /// Those of this window, whether or not it has focus.
    Named(&'a WindowId),
}

impl<'a> Semantics<'a> {
    fn requested(include_accessibility: bool, window: Option<&'a WindowId>) -> Self {
        match window {
            _ if !include_accessibility => Self::Unread,
            Some(window) => Self::Named(window),
            None => Self::Focused,
        }
    }

    /// What the observation `grounding` records read, for an observation
    /// taken the same way.
    pub(crate) fn of(grounding: &'a ObservationGrounding) -> Self {
        Self::requested(
            grounding.include_accessibility,
            grounding.accessibility_window.as_ref(),
        )
    }

    fn read(self) -> bool {
        !matches!(self, Self::Unread)
    }

    fn named_window(self) -> Option<&'a WindowId> {
        match self {
            Self::Named(window) => Some(window),
            Self::Unread | Self::Focused => None,
        }
    }
}

/// Checks request arguments without selecting or starting a desktop.
pub(crate) fn validate_observe_shape(request: &ObserveRequest) -> Result<(), ProtocolError> {
    if request.accessibility_window.is_some() && !request.include_accessibility {
        return Err(ProtocolError::invalid_request(
            "accessibility_window names the window whose elements to read, so it needs include_accessibility to be true",
        ));
    }
    Ok(())
}

pub(crate) async fn observe(
    request_id: RequestId,
    request: ObserveRequest,
    state: &ServiceState,
    desktop: &Desktop,
    connection_id: waldo_protocol::ConnectionId,
) -> ServerMessage {
    let ObserveRequest {
        source,
        continue_from,
        include_accessibility,
        accessibility_window,
        desktop: _,
    } = request;
    let previous = if let Some(previous_id) = continue_from {
        let controller = state.controller.lock().await;
        // The same source selector can name an output on two desktops, so
        // continuity is with an earlier observation of this desktop only.
        let Some(previous) = controller
            .observation_on(connection_id, desktop.id, previous_id)
            .cloned()
        else {
            return ServerMessage::Error {
                request_id: Some(request_id),
                error: ProtocolError {
                    code: ErrorCode::StaleObservation,
                    message: "continue_from references an observation which is not retained for this connection on this desktop".into(),
                    retryable: true,
                },
            };
        };
        if previous.source != source {
            return ServerMessage::Error {
                request_id: Some(request_id),
                error: ProtocolError::invalid_request(
                    "continue_from must reference the same observation source",
                ),
            };
        }
        Some((previous_id, previous))
    } else {
        None
    };

    match capture_observation(
        source,
        Semantics::requested(include_accessibility, accessibility_window.as_ref()),
        state,
        desktop,
        connection_id,
        None,
    )
    .await
    {
        Ok(captured) => {
            let mut continuation = None;
            if let Some((previous_id, previous)) = previous {
                let Some(current) = state
                    .controller
                    .lock()
                    .await
                    .observation(connection_id, captured.observation.id)
                    .cloned()
                else {
                    return ServerMessage::Error {
                        request_id: Some(request_id),
                        error: ProtocolError {
                            code: ErrorCode::StaleObservation,
                            message: "continued observation was evicted before its continuity could be reported".into(),
                            retryable: true,
                        },
                    };
                };
                continuation = Some(ObservationContinuation {
                    from: previous_id,
                    frame_changed: frame_changed_since(&captured, &previous, desktop).await,
                    geometry_changed: geometry_changed(&previous, &current),
                    focus_changed: previous.focused_window != current.focused_window,
                });
            }
            ServerMessage::Observed {
                request_id,
                observation: Observation {
                    continuation,
                    ..captured.observation
                },
            }
        }
        Err(error) => ServerMessage::Error {
            request_id: Some(request_id),
            error,
        },
    }
}

/// A recorded observation with the frame evidence it was recorded with, so a
/// caller comparing frames never depends on the observation still being
/// retained after other clients have observed.
pub(crate) struct CapturedObservation {
    pub(crate) observation: Observation,
    pub(crate) application_frame_fingerprint: u64,
    /// The frame without the pointer's own image, as a PNG.
    pub(crate) application_png: std::sync::Arc<[u8]>,
    /// Whether the accessibility snapshot covered the whole window tree;
    /// false when it was cut short or no snapshot was taken.
    pub(crate) accessibility_complete: bool,
}

impl CapturedObservation {
    /// How the observation's frame compares with an earlier one of its
    /// source: `fingerprint` and `pixels` are that frame's without the
    /// pointer's own image. Where they differ as a block cursor's blink would
    /// make them, the source is captured for up to a second more to see which
    /// it is. Answers `cancelled` where `cancellation` interrupts that.
    pub(crate) async fn compared_with(
        &self,
        fingerprint: u64,
        pixels: &FramePixels,
        desktop: &Desktop,
        cancellation: Option<&ExecutionToken>,
    ) -> Result<Watched, ProtocolError> {
        if fingerprint == self.application_frame_fingerprint {
            return Ok(Watched::Blink);
        }
        let (earlier, later) = (pixels.png(), std::sync::Arc::clone(&self.application_png));
        let scale = self.observation.coordinates.scale;
        let source = self.observation.source.clone();
        let inspector = std::sync::Arc::clone(&desktop.inspector);
        let capturer = std::sync::Arc::clone(&desktop.capturer);
        let token = cancellation.cloned();
        tokio::task::spawn_blocking(move || {
            changed_beyond_caret(
                &earlier,
                &later,
                scale,
                || token.as_ref().is_some_and(ExecutionToken::is_cancelled),
                || {
                    capture_frame(
                        &source,
                        inspector.as_ref(),
                        capturer.as_ref(),
                        false,
                        token.as_ref(),
                    )
                    .map(|frame| frame.application_png)
                },
            )
        })
        .await
        .map_err(|error| {
            ProtocolError::backend_failure(format!("could not compare two frames: {error}"), true)
        })??
        .ok_or_else(|| ProtocolError::cancelled("a Stop interrupted the frame comparison"))
    }
}

/// Whether what the application shows in `captured` has changed since the
/// observation `previous` records, by more than a caret or a block cursor
/// blinking.
async fn frame_changed_since(
    captured: &CapturedObservation,
    previous: &ObservationGrounding,
    desktop: &Desktop,
) -> bool {
    let fingerprint = previous.application_frame_fingerprint;
    match &previous.application_pixels {
        // Where the source can no longer be captured to tell a cursor's blink
        // from a change, the difference that was seen is reported.
        Some(pixels) => captured
            .compared_with(fingerprint, pixels, desktop, None)
            .await
            .map_or(true, |watched| watched == Watched::Change),
        // Without the pixels, all that is known is whether anything differs.
        None => fingerprint != captured.application_frame_fingerprint,
    }
}

/// A frame captured but not yet recorded as an observation, with no
/// accessibility state read for it.
pub(crate) struct SampledFrame {
    frame: CapturedFrame,
    pub(crate) frame_fingerprint: u64,
    /// How long capturing the frame took.
    pub(crate) duration: std::time::Duration,
}

impl SampledFrame {
    pub(crate) fn application_frame_fingerprint(&self) -> u64 {
        self.frame.application_frame_fingerprint
    }

    /// The frame without the pointer's own image, as a PNG.
    pub(crate) fn application_png(&self) -> std::sync::Arc<[u8]> {
        std::sync::Arc::clone(&self.frame.application_png)
    }

    /// How many physical pixels of the frame make a logical pixel.
    pub(crate) fn scale(&self) -> f64 {
        self.frame.output.scale
    }
}

pub(crate) async fn capture_observation(
    source: SourceSelector,
    semantics: Semantics<'_>,
    state: &ServiceState,
    desktop: &Desktop,
    connection_id: waldo_protocol::ConnectionId,
    cancellation: Option<&ExecutionToken>,
) -> Result<CapturedObservation, ProtocolError> {
    let sampled = sample_frame(&source, semantics.read(), desktop, cancellation).await?;
    record_sampled_frame(
        source,
        sampled,
        semantics,
        state,
        desktop,
        connection_id,
        cancellation,
    )
    .await
}

/// Captures a frame of `source`, inspecting the desktop's windows too where
/// `include_windows` is set, without recording it.
pub(crate) async fn sample_frame(
    source: &SourceSelector,
    include_windows: bool,
    desktop: &Desktop,
    cancellation: Option<&ExecutionToken>,
) -> Result<SampledFrame, ProtocolError> {
    let capture_source = source.clone();
    let inspector = std::sync::Arc::clone(&desktop.inspector);
    let capturer = std::sync::Arc::clone(&desktop.capturer);
    let capture_token = cancellation.cloned();
    let started = std::time::Instant::now();
    let captured = tokio::task::spawn_blocking(move || {
        capture_frame(
            &capture_source,
            inspector.as_ref(),
            capturer.as_ref(),
            include_windows,
            capture_token.as_ref(),
        )
    })
    .await;
    let frame = match captured {
        Ok(Ok(captured)) => captured,
        Ok(Err(error)) => return Err(error),
        Err(error) => return Err(ProtocolError::backend_failure(error.to_string(), true)),
    };
    let duration = started.elapsed();
    check_capture_cancellation(cancellation)?;
    Ok(SampledFrame {
        frame_fingerprint: frame_fingerprint(&frame.capture.png),
        frame,
        duration,
    })
}

/// Records a sampled frame of `source` as an observation, reading the
/// accessibility state `semantics` asks for beside it.
pub(crate) async fn record_sampled_frame(
    source: SourceSelector,
    sampled: SampledFrame,
    semantics: Semantics<'_>,
    state: &ServiceState,
    desktop: &Desktop,
    connection_id: waldo_protocol::ConnectionId,
    cancellation: Option<&ExecutionToken>,
) -> Result<CapturedObservation, ProtocolError> {
    let SampledFrame {
        frame:
            CapturedFrame {
                inspected,
                output,
                logical_bounds,
                provenance,
                capture,
                application_frame_fingerprint,
                application_png,
            },
        frame_fingerprint,
        ..
    } = sampled;
    let focused_window = inspected.focused_window.clone();
    let observation_id = state.controller.lock().await.record_observation(
        connection_id,
        desktop.id,
        ObservationGrounding {
            source: source.clone(),
            output_id: output.id.clone(),
            output_logical_bounds: output.logical_bounds,
            observed_logical_bounds: logical_bounds,
            scale: output.scale,
            transform: output.transform,
            focused_window: focused_window.clone(),
            include_accessibility: semantics.read(),
            accessibility_window: semantics.named_window().cloned(),
            cursor_position: None,
            frame_fingerprint,
            application_frame_fingerprint,
            application_pixels: Some(FramePixels::new(std::sync::Arc::clone(&application_png))),
        },
    );
    // A desktop whose end began while it was being captured grounds nothing.
    let Ok(observation_id) = observation_id else {
        return Err(state.desktops.gone(desktop.id));
    };
    let pixel_size = waldo_protocol::PixelSize {
        width: capture.width,
        height: capture.height,
    };

    let (
        accessibility,
        focused_element,
        accessibility_available,
        accessibility_complete,
        accessibility_limitation,
    ) = if semantics.read() {
        match (
            &desktop.accessibility,
            window_to_read(semantics, &inspected, &output.id),
        ) {
            (None, _) => (
                Vec::new(),
                None,
                false,
                false,
                Some(no_backend_limitation(desktop)),
            ),
            (Some(_), Err(limitation)) => (Vec::new(), None, false, false, Some(limitation)),
            (Some(backend), Ok(window)) => {
                let backend = std::sync::Arc::clone(backend);
                let cancellation = cancellation.cloned();
                let window = window.clone();
                let desktop_windows = inspected.windows.clone();
                match tokio::task::spawn_blocking(move || {
                    check_capture_cancellation(cancellation.as_ref())?;
                    Ok(
                        match backend.snapshot(
                            &window,
                            &desktop_windows,
                            logical_bounds,
                            cancellation.as_ref(),
                        ) {
                            Ok(snapshot) => snapshot_evidence(snapshot),
                            Err(error) if error.code == ErrorCode::Cancelled => return Err(error),
                            Err(error) => (
                                Vec::new(),
                                None,
                                false,
                                false,
                                Some(format!("accessibility snapshot failed: {}", error.message)),
                            ),
                        },
                    )
                })
                .await
                {
                    Ok(Ok(evidence)) => evidence,
                    Ok(Err(error)) => return Err(error),
                    Err(error) => (
                        Vec::new(),
                        None,
                        false,
                        false,
                        Some(format!("accessibility snapshot task failed: {error}")),
                    ),
                }
            }
        }
    } else {
        (Vec::new(), None, false, false, None)
    };
    // An application goes on reporting an element focused within a window
    // that has lost focus, and input would not reach that element.
    let focused_element = focused_element.filter(|_| {
        semantics
            .named_window()
            .is_none_or(|named| focused_window.as_ref() == Some(named))
    });

    let observation = Observation {
        id: observation_id,
        desktop_id: desktop.id,
        captured_at_unix_ms: capture.captured_at_unix_ms,
        source,
        stable_output_id: output.id,
        capture: provenance,
        image: ImageData {
            mime_type: "image/png".into(),
            data_base64: BASE64.encode(capture.png),
        },
        coordinates: CoordinateMapping {
            source_pixels: pixel_size,
            model_image_pixels: pixel_size,
            logical_bounds,
            scale: output.scale,
            transform: output.transform,
        },
        focus: FocusState {
            window_id: focused_window,
            element: focused_element,
        },
        accessibility,
        accessibility_available,
        accessibility_limitation,
        continuation: None,
    };
    Ok(CapturedObservation {
        observation,
        application_frame_fingerprint,
        application_png,
        accessibility_complete,
    })
}

/// The observation's accessibility evidence from a snapshot that was taken:
/// nodes, focus, availability, completeness, and the limitation sentences
/// that tell the agent what the snapshot could not establish. A snapshot
/// that found no tree for the window gives no evidence: its semantics are
/// unavailable, not a tree with nothing in it.
pub(crate) fn snapshot_evidence(
    snapshot: waldo_accessibility::AccessibilitySnapshot,
) -> (
    Vec<waldo_protocol::AccessibilityNode>,
    Option<waldo_protocol::ElementHandle>,
    bool,
    bool,
    Option<String>,
) {
    let limitation = (!snapshot.limitations.is_empty()).then(|| snapshot.limitations.join("; "));
    (
        snapshot.nodes,
        snapshot.focused,
        snapshot.coverage != TreeCoverage::NotFound,
        snapshot.coverage == TreeCoverage::Whole,
        limitation,
    )
}

/// Why a desktop has no accessibility backend: its initialisation failure,
/// where it had one.
pub(crate) fn no_backend_limitation(desktop: &Desktop) -> String {
    desktop
        .capabilities
        .accessibility
        .limitation
        .clone()
        .unwrap_or_else(|| "this desktop has no accessibility backend".to_owned())
}

/// Tells the agent why an observation with no focused window has no
/// semantics: they are read for that window unless the request names one.
const NO_FOCUSED_WINDOW_LIMITATION: &str = "no window has focus and the observation named none in accessibility_window, so no elements were read: observe again with the window to read named there, which needs no focus";

/// Tells the agent why the window's semantics were not read.
const UNKNOWN_PROCESS_LIMITATION: &str = "Niri does not report the window's process, so its accessible application could not be identified";

/// The window whose elements `semantics` asks for; otherwise the limitation
/// saying why its elements cannot be read. A window named for its elements
/// has to be on the workspace that `output`, the one observed, shows.
fn window_to_read<'a>(
    semantics: Semantics<'_>,
    inspected: &'a NiriSnapshot,
    output: &OutputId,
) -> Result<&'a WindowState, String> {
    let open = |id: &WindowId| inspected.windows.iter().find(|window| &window.id == id);
    let window = match semantics.named_window() {
        Some(named) => {
            let window = open(named).ok_or_else(|| {
                format!(
                    "window {}, named in accessibility_window, is not open: Query with include_windows lists the windows that are",
                    named.0
                )
            })?;
            if !inspected.shows(window, output) {
                return Err(format!(
                    "window {}, named in accessibility_window, is not on the workspace the observed output shows, so its elements were not read: Query gives the output and workspace it is on",
                    named.0
                ));
            }
            window
        }
        None => inspected
            .focused_window
            .as_ref()
            .and_then(open)
            .ok_or_else(|| NO_FOCUSED_WINDOW_LIMITATION.to_owned())?,
    };
    if window.pid.is_none() {
        return Err(UNKNOWN_PROCESS_LIMITATION.to_owned());
    }
    Ok(window)
}

pub(crate) struct CapturedFrame {
    /// The desktop as Niri reported it just before the frame, its windows
    /// included where they were asked for.
    pub(crate) inspected: NiriSnapshot,
    pub(crate) output: OutputState,
    pub(crate) logical_bounds: LogicalRect,
    pub(crate) provenance: CaptureProvenance,
    pub(crate) capture: Capture,
    pub(crate) application_frame_fingerprint: u64,
    /// The frame without the pointer's own image.
    pub(crate) application_png: std::sync::Arc<[u8]>,
}

fn check_capture_cancellation(cancellation: Option<&ExecutionToken>) -> Result<(), ProtocolError> {
    if cancellation.is_some_and(ExecutionToken::is_cancelled) {
        return Err(ProtocolError::cancelled(
            "the action batch was cancelled during capture",
        ));
    }
    Ok(())
}

pub(crate) fn capture_frame(
    source: &SourceSelector,
    inspector: &dyn waldo_niri::SessionInspector,
    capturer: &dyn ScreenCapturer,
    include_windows: bool,
    cancellation: Option<&ExecutionToken>,
) -> Result<CapturedFrame, ProtocolError> {
    check_capture_cancellation(cancellation)?;
    let snapshot = inspector
        .inspect(include_windows || matches!(source, SourceSelector::Window { .. }))
        .map_err(|error| ProtocolError::backend_failure(error.to_string(), true))?;
    let resolved = resolve_capture_source(source, &snapshot)?;
    let output = snapshot
        .outputs
        .iter()
        .find(|output| output.id == resolved.output_id)
        .cloned()
        .ok_or_else(|| {
            target_error(format!(
                "Niri output is unavailable: {}",
                resolved.output_id.0
            ))
        })?;
    let logical_bounds = resolved.region.unwrap_or(output.logical_bounds);
    let output_local_bounds = resolved.region.map(|region| LogicalRect {
        origin: LogicalPoint {
            x: region.origin.x - output.logical_bounds.origin.x,
            y: region.origin.y - output.logical_bounds.origin.y,
        },
        width: region.width,
        height: region.height,
    });
    check_capture_cancellation(cancellation)?;
    let capture = match resolved.region {
        Some(region) => {
            let (x, y, width, height) = region_coordinates(region, output.logical_bounds)?;
            capturer.capture_region(&output.name, x, y, width, height)
        }
        None => capturer.capture_output(&output.name),
    }
    .map_err(|error| ProtocolError::backend_failure(error.to_string(), true))?;
    check_capture_cancellation(cancellation)?;
    let application_capture = match resolved.region {
        Some(region) => {
            let (x, y, width, height) = region_coordinates(region, output.logical_bounds)?;
            capturer.capture_application_region(&output.name, x, y, width, height)
        }
        None => capturer.capture_application_output(&output.name),
    }
    .map_err(|error| ProtocolError::backend_failure(error.to_string(), true))?;
    check_capture_cancellation(cancellation)?;

    Ok(CapturedFrame {
        inspected: snapshot,
        output,
        logical_bounds,
        provenance: CaptureProvenance {
            route: resolved.route,
            output_local_bounds,
        },
        capture,
        application_frame_fingerprint: frame_fingerprint(&application_capture.png),
        application_png: application_capture.png.into(),
    })
}

#[derive(Debug)]
struct ResolvedCaptureSource {
    output_id: waldo_protocol::OutputId,
    region: Option<waldo_protocol::LogicalRect>,
    route: CaptureRoute,
}

fn resolve_capture_source(
    source: &SourceSelector,
    snapshot: &NiriSnapshot,
) -> Result<ResolvedCaptureSource, ProtocolError> {
    match source {
        SourceSelector::Output { output_id } => Ok(ResolvedCaptureSource {
            output_id: output_id.clone(),
            region: None,
            route: CaptureRoute::FullOutput,
        }),
        SourceSelector::Region { output_id, region } => Ok(ResolvedCaptureSource {
            output_id: output_id.clone(),
            region: Some(*region),
            route: CaptureRoute::OutputRegion,
        }),
        SourceSelector::Window { window_id } => {
            let window = snapshot
                .windows
                .iter()
                .find(|window| &window.id == window_id)
                .ok_or_else(|| {
                    target_error(format!("Niri window is unavailable: {}", window_id.0))
                })?;
            if !window.capture.available {
                return Err(ProtocolError::unsupported_capability(
                    window.capture.limitation.clone().unwrap_or_else(|| {
                        format!("Niri window {} cannot be captured directly", window_id.0)
                    }),
                ));
            }
            let output_id = window.output_id.clone().ok_or_else(|| {
                target_error(format!(
                    "Niri has not assigned window {} to an output",
                    window_id.0
                ))
            })?;
            if !snapshot.shows(window, &output_id) {
                return Err(target_error(format!(
                    "Niri window {} is on a workspace that its output does not show, so there is no picture of it, and observing it again gives none. A window action that focuses it shows its workspace; then observe it",
                    window_id.0
                )));
            }
            if !window.focused {
                return Err(ProtocolError {
                    code: ErrorCode::FocusChanged,
                    message: format!(
                        "Niri window {} is not foreground; focus it before direct window observation, or observe its output instead",
                        window_id.0
                    ),
                    retryable: true,
                });
            }
            let bounds = window.logical_bounds.ok_or_else(|| {
                ProtocolError::unsupported_capability(format!(
                    "Niri does not expose screen bounds for window {}; observe its output instead",
                    window_id.0
                ))
            })?;
            Ok(ResolvedCaptureSource {
                output_id,
                region: Some(bounds),
                route: CaptureRoute::VisibleWindowCrop,
            })
        }
    }
}

fn geometry_changed(previous: &ObservationGrounding, current: &ObservationGrounding) -> bool {
    previous.output_id != current.output_id
        || previous.output_logical_bounds != current.output_logical_bounds
        || previous.observed_logical_bounds != current.observed_logical_bounds
        || previous.scale != current.scale
        || previous.transform != current.transform
}

pub(crate) fn frame_fingerprint(png: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    png.hash(&mut hasher);
    hasher.finish()
}

fn whole(value: f64) -> bool {
    value.is_finite() && value.fract() == 0.0
}

pub(crate) fn validate_region_shape(
    region: waldo_protocol::LogicalRect,
) -> Result<(), ProtocolError> {
    if ![
        region.origin.x,
        region.origin.y,
        region.width,
        region.height,
    ]
    .iter()
    .copied()
    .all(whole)
    {
        return Err(ProtocolError::invalid_request(
            "capture region must use finite whole logical pixels",
        ));
    }
    if region.width <= 0.0 || region.height <= 0.0 {
        return Err(ProtocolError::invalid_request(
            "capture region must have a positive width and height",
        ));
    }
    if region.width > f64::from(i32::MAX) || region.height > f64::from(i32::MAX) {
        return Err(ProtocolError::invalid_request(
            "capture region coordinate exceeds the protocol range",
        ));
    }
    Ok(())
}

/// Converts a client-supplied desktop region into the output-local whole
/// pixels screencopy takes. A region the client could not have meant is an
/// invalid request; output geometry the compositor reported in fractional
/// pixels is a backend fault the client cannot repair by rewording.
fn region_coordinates(
    region: waldo_protocol::LogicalRect,
    output: waldo_protocol::LogicalRect,
) -> Result<(i32, i32, i32, i32), ProtocolError> {
    validate_region_shape(region)?;
    if ![
        output.origin.x,
        output.origin.y,
        output.width,
        output.height,
    ]
    .iter()
    .copied()
    .all(whole)
    {
        return Err(ProtocolError::backend_failure(
            "the selected output's logical geometry is not whole pixels, so a region cannot be captured",
            false,
        ));
    }
    let local_x = region.origin.x - output.origin.x;
    let local_y = region.origin.y - output.origin.y;
    if local_x < 0.0
        || local_y < 0.0
        || local_x + region.width > output.width
        || local_y + region.height > output.height
    {
        return Err(ProtocolError::invalid_request(
            "capture region lies outside the selected output",
        ));
    }
    let convert = |value: f64| {
        i32::try_from(value as i64).map_err(|_| {
            ProtocolError::invalid_request("capture region coordinate exceeds the protocol range")
        })
    };
    Ok((
        convert(local_x)?,
        convert(local_y)?,
        convert(region.width)?,
        convert(region.height)?,
    ))
}

fn target_error(message: String) -> ProtocolError {
    ProtocolError {
        code: ErrorCode::TargetLost,
        message,
        retryable: true,
    }
}

#[cfg(test)]
mod tests {
    use waldo_niri::NiriSnapshot;
    use waldo_protocol::{
        ErrorCode, LogicalPoint, LogicalRect, OutputId, OutputState, OutputTransform,
        SourceSelector, WindowId, WindowState, WorkspaceId, WorkspaceState,
    };

    use waldo_accessibility::TreeCoverage;

    use super::{
        Semantics, region_coordinates, resolve_capture_source, snapshot_evidence, window_to_read,
    };

    #[test]
    fn what_a_snapshot_could_not_establish_is_explained_to_the_agent() {
        let snapshot =
            |coverage, limitations: &[&str]| waldo_accessibility::AccessibilitySnapshot {
                nodes: Vec::new(),
                focused: None,
                coverage,
                limitations: limitations.iter().map(|&line| line.to_owned()).collect(),
            };

        let (_, _, available, complete, limitation) = snapshot_evidence(snapshot(
            TreeCoverage::CutShort,
            &[
                waldo_accessibility::UNANCHORED_BOUNDS_LIMITATION,
                waldo_accessibility::HIDDEN_LEFT_OUT_LIMITATION,
            ],
        ));
        assert!(available);
        assert!(!complete);
        let limitation = limitation.expect("a cut-short tree must be explained");
        assert!(
            limitation.contains("more elements than are listed"),
            "{limitation}"
        );
        assert!(limitation.contains("could not be anchored"), "{limitation}");

        let (_, _, available, complete, limitation) =
            snapshot_evidence(snapshot(TreeCoverage::Whole, &[]));
        assert!(available);
        assert!(complete);
        assert_eq!(limitation, None);

        let (_, _, available, complete, limitation) = snapshot_evidence(snapshot(
            TreeCoverage::NotFound,
            &[
                "the window's accessibility tree was not found: no accessible application belongs to process 42, which serves the window",
            ],
        ));
        assert!(!available, "a tree that was not found is no evidence");
        assert!(!complete);
        assert!(limitation.unwrap().contains("not found"));
    }

    const OUTPUT: LogicalRect = LogicalRect {
        origin: LogicalPoint { x: 2560.0, y: 0.0 },
        width: 2560.0,
        height: 1440.0,
    };

    #[test]
    fn desktop_regions_are_converted_to_output_local_coordinates() {
        let region = LogicalRect {
            origin: LogicalPoint { x: 2660.0, y: 50.0 },
            width: 640.0,
            height: 480.0,
        };

        assert_eq!(
            region_coordinates(region, OUTPUT).unwrap(),
            (100, 50, 640, 480)
        );
    }

    #[test]
    fn fractional_or_out_of_bounds_regions_fail_instead_of_shifting() {
        let fractional = LogicalRect {
            origin: LogicalPoint { x: 2560.5, y: 0.0 },
            width: 100.0,
            height: 100.0,
        };
        let crossing = LogicalRect {
            origin: LogicalPoint { x: 5000.0, y: 0.0 },
            width: 200.0,
            height: 100.0,
        };

        for region in [fractional, crossing] {
            let error = region_coordinates(region, OUTPUT).unwrap_err();
            assert_eq!(error.code, ErrorCode::InvalidRequest, "{}", error.message);
            assert!(!error.retryable, "{}", error.message);
        }
    }

    #[test]
    fn fractional_output_geometry_is_the_backend_fault_not_the_request() {
        let region = LogicalRect {
            origin: LogicalPoint { x: 2660.0, y: 50.0 },
            width: 640.0,
            height: 480.0,
        };
        let fractional_output = LogicalRect {
            origin: LogicalPoint { x: 2560.5, y: 0.0 },
            ..OUTPUT
        };

        let error = region_coordinates(region, fractional_output).unwrap_err();

        assert_eq!(error.code, ErrorCode::BackendFailure, "{}", error.message);
        assert!(!error.retryable, "{}", error.message);
    }

    #[test]
    fn elements_are_read_of_the_named_window_only_where_the_output_shows_it() {
        let output = OutputId("DP-2".into());
        let workspace = |id, active| WorkspaceState {
            id: WorkspaceId::new(id),
            index: 1,
            name: None,
            output_id: Some(output.clone()),
            focused: active,
            active,
        };
        let window = |id: &str, workspace, pid| WindowState {
            id: WindowId(id.into()),
            title: None,
            application_id: None,
            pid,
            logical_size: None,
            logical_bounds: None,
            is_floating: false,
            capture: waldo_protocol::WindowCaptureCapability::default(),
            focused: id == "10",
            workspace_id: Some(WorkspaceId::new(workspace)),
            output_id: Some(output.clone()),
        };
        let mut snapshot = NiriSnapshot::unavailable("test");
        snapshot.workspaces = vec![workspace(1, true), workspace(2, false)];
        snapshot.windows = vec![
            window("10", 1, Some(42)),
            window("11", 1, Some(43)),
            window("12", 2, Some(43)),
            window("13", 1, None),
        ];
        snapshot.focused_window = Some(WindowId("10".into()));
        let read = |semantics: Semantics<'_>, snapshot: &NiriSnapshot| {
            window_to_read(semantics, snapshot, &output).map(|window| window.id.0.clone())
        };
        let named = |id: &str| WindowId(id.into());

        assert_eq!(read(Semantics::Focused, &snapshot), Ok("10".into()));
        assert_eq!(
            read(Semantics::Named(&named("11")), &snapshot),
            Ok("11".into())
        );
        for (id, cause) in [
            ("12", "is not on the workspace"),
            ("13", "does not report the window's process"),
            ("99", "is not open"),
        ] {
            let limitation = read(Semantics::Named(&named(id)), &snapshot).unwrap_err();
            assert!(limitation.contains(cause), "{limitation}");
        }

        snapshot.focused_window = None;
        assert!(read(Semantics::Focused, &snapshot).is_err());
        assert!(read(Semantics::Named(&named("11")), &snapshot).is_ok());
    }

    #[test]
    fn visible_window_capture_requires_exact_screen_bounds() {
        let mut snapshot = NiriSnapshot::unavailable("test");
        snapshot.outputs = vec![OutputState {
            id: OutputId("DP-2".into()),
            name: "DP-2".into(),
            logical_bounds: OUTPUT,
            pixel_size: None,
            scale: 1.0,
            transform: OutputTransform::Normal,
            focused: true,
        }];
        snapshot.workspaces = vec![WorkspaceState {
            id: WorkspaceId::new(1),
            index: 1,
            name: None,
            output_id: Some(OutputId("DP-2".into())),
            focused: true,
            active: true,
        }];
        snapshot.windows = vec![WindowState {
            id: WindowId("10".into()),
            title: None,
            application_id: None,
            pid: None,
            logical_size: None,
            logical_bounds: Some(LogicalRect {
                origin: LogicalPoint {
                    x: 3000.0,
                    y: 200.0,
                },
                width: 400.0,
                height: 300.0,
            }),
            is_floating: true,
            capture: waldo_protocol::WindowCaptureCapability {
                available: true,
                limitation: None,
            },
            focused: true,
            workspace_id: Some(WorkspaceId::new(1)),
            output_id: Some(OutputId("DP-2".into())),
        }];

        let resolved = resolve_capture_source(
            &SourceSelector::Window {
                window_id: WindowId("10".into()),
            },
            &snapshot,
        )
        .unwrap();
        assert_eq!(resolved.region, snapshot.windows[0].logical_bounds);
        assert_eq!(
            resolved.route,
            waldo_protocol::CaptureRoute::VisibleWindowCrop
        );

        let refusal = |snapshot: &NiriSnapshot| {
            resolve_capture_source(
                &SourceSelector::Window {
                    window_id: WindowId("10".into()),
                },
                snapshot,
            )
            .unwrap_err()
        };
        snapshot.windows[0].focused = false;
        assert_eq!(
            refusal(&snapshot).code,
            waldo_protocol::ErrorCode::FocusChanged
        );

        // A window on a hidden workspace has no focus either, and being told
        // only of the focus would leave out why there is no picture of it.
        snapshot.workspaces[0].active = false;
        let hidden = refusal(&snapshot);
        assert_eq!(hidden.code, waldo_protocol::ErrorCode::TargetLost);
        assert!(hidden.message.contains("workspace"), "{}", hidden.message);
        snapshot.workspaces[0].active = true;

        snapshot.windows[0].focused = true;
        snapshot.windows[0].logical_bounds = None;
        assert!(
            resolve_capture_source(
                &SourceSelector::Window {
                    window_id: WindowId("10".into()),
                },
                &snapshot,
            )
            .is_err()
        );

        snapshot.windows[0].logical_bounds = Some(OUTPUT);
        snapshot.windows[0].is_floating = false;
        snapshot.windows[0].capture = waldo_protocol::WindowCaptureCapability {
            available: false,
            limitation: Some("tiled-window capture is unavailable".into()),
        };
        let error = resolve_capture_source(
            &SourceSelector::Window {
                window_id: WindowId("10".into()),
            },
            &snapshot,
        )
        .unwrap_err();
        assert_eq!(error.code, waldo_protocol::ErrorCode::UnsupportedCapability);
        assert!(error.message.contains("tiled-window"));
    }
}
