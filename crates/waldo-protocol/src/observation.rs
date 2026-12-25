use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    CoordinateMapping, DesktopId, ElementHandle, LogicalRect, ObservationId, OutputId,
    SourceSelector, WindowId,
};

/// How the compositor pixels behind a requested observation were obtained.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureRoute {
    FullOutput,
    OutputRegion,
    /// A visible floating window represented by its exact region in the output image.
    VisibleWindowCrop,
}

/// Honest provenance for the image bytes in an observation.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
pub struct CaptureProvenance {
    pub route: CaptureRoute,
    /// The output-local logical rectangle supplied to screencopy, when cropped.
    pub output_local_bounds: Option<LogicalRect>,
}

/// Observable relationship between a continued observation and its predecessor.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
pub struct ObservationContinuation {
    pub from: ObservationId,
    /// Whether what the application shows differs, by more than a caret or a
    /// terminal's block cursor blinking. The pointer's own image is left out.
    pub frame_changed: bool,
    pub geometry_changed: bool,
    pub focus_changed: bool,
}

/// An image carried inline across the controller boundary.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
pub struct ImageData {
    pub mime_type: String,
    pub data_base64: String,
}

/// Session-scoped focus and target identity captured with a frame.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
pub struct FocusState {
    pub window_id: Option<WindowId>,
    pub element: Option<ElementHandle>,
}

/// Compact semantic evidence from AT-SPI.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
pub struct AccessibilityNode {
    pub handle: ElementHandle,
    pub application: String,
    pub window_id: Option<WindowId>,
    pub role: String,
    pub name: Option<String>,
    pub value: Option<String>,
    pub text: Option<String>,
    pub states: Vec<String>,
    pub bounds: Option<LogicalRect>,
    pub actions: Vec<String>,
    pub children: Vec<ElementHandle>,
}

/// A screenshot and the state required to ground actions against it.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
pub struct Observation {
    pub id: ObservationId,
    /// The desktop this frame shows, and the one a batch citing it runs on.
    pub desktop_id: DesktopId,
    pub captured_at_unix_ms: u64,
    pub source: SourceSelector,
    pub stable_output_id: OutputId,
    pub capture: CaptureProvenance,
    pub image: ImageData,
    pub coordinates: CoordinateMapping,
    pub focus: FocusState,
    pub accessibility: Vec<AccessibilityNode>,
    /// Whether `accessibility` holds the semantics of the window the request
    /// asked for, the focused one unless it named another: false where none
    /// were requested and where none could be read, so an empty
    /// `accessibility` beside it says nothing of what the window contains.
    pub accessibility_available: bool,
    /// Why requested accessibility evidence is missing, partial or without
    /// screen positions, one clause per cause joined by "; ". The causes:
    /// the desktop has no accessibility backend, with the reason it failed
    /// to start where it had one; no window has focus and the request named
    /// none; the window it named is not open, or is not on the workspace the
    /// observed output shows; Niri does not report the window's process; the
    /// window's tree was not found, because no accessible application was
    /// shown to be the window's own or none of that application's windows was
    /// shown to be the observed one; the snapshot failed; the tree was too
    /// large to read whole; and the application's coordinates could not be
    /// placed on the screen, so elements below the window carry no bounds.
    /// Only with the last two is `accessibility_available` true beside a
    /// cause.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accessibility_limitation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuation: Option<ObservationContinuation>,
}
