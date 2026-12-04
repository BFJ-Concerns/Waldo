use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    LogicalRect, LogicalSize, OutputId, OutputTransform, PixelSize, WindowId, WorkspaceId,
};

/// Availability and limits for one controller backend.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
pub struct BackendCapability {
    pub available: bool,
    pub version: Option<String>,
    pub limitation: Option<String>,
}

impl BackendCapability {
    /// Describes a backend which the current controller cannot use.
    pub fn unavailable(limitation: impl Into<String>) -> Self {
        Self {
            available: false,
            version: None,
            limitation: Some(limitation.into()),
        }
    }
}

/// The concrete operations enabled in the active desktop session.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
pub struct Capabilities {
    pub screencopy: BackendCapability,
    pub virtual_pointer: BackendCapability,
    pub virtual_keyboard: BackendCapability,
    pub niri_ipc: BackendCapability,
    pub accessibility: BackendCapability,
    pub clipboard: BackendCapability,
    pub physical_input_detection: BackendCapability,
    /// Unavailable: no driving-indicator backend is implemented.
    pub driving_indicator: BackendCapability,
    /// Whether this machine can run a private desktop beside the live one.
    /// It is a fact about the controller's machine, the same whichever
    /// desktop the rest of this record describes.
    pub private_desktop: BackendCapability,
    /// Whether the desktop queried has an XWayland display for X11 clients.
    #[serde(default = "x11_unreported")]
    pub x11: BackendCapability,
}

fn x11_unreported() -> BackendCapability {
    BackendCapability::unavailable("X11 support was not reported")
}

impl Capabilities {
    /// A truthful baseline for a controller with no desktop backends attached.
    pub fn unavailable() -> Self {
        Self::unavailable_because("backend not initialised")
    }

    /// Every backend unavailable for one stated reason.
    pub fn unavailable_because(reason: impl Into<String>) -> Self {
        let reason = reason.into();
        let limitation = || BackendCapability::unavailable(reason.clone());
        Self {
            screencopy: limitation(),
            virtual_pointer: limitation(),
            virtual_keyboard: limitation(),
            niri_ipc: limitation(),
            accessibility: limitation(),
            clipboard: limitation(),
            physical_input_detection: limitation(),
            driving_indicator: BackendCapability::unavailable(
                "no driving-indicator backend is implemented",
            ),
            private_desktop: limitation(),
            x11: limitation(),
        }
    }
}

/// One output in the active Niri layout.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
pub struct OutputState {
    pub id: OutputId,
    pub name: String,
    pub logical_bounds: LogicalRect,
    pub pixel_size: Option<PixelSize>,
    pub scale: f64,
    pub transform: OutputTransform,
    pub focused: bool,
}

/// One positively identified Niri window.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
pub struct WindowState {
    pub id: WindowId,
    pub title: Option<String>,
    pub application_id: Option<String>,
    /// Process which owns the window's Wayland connection, where Niri knows it.
    #[serde(default)]
    pub pid: Option<u32>,
    pub logical_bounds: Option<LogicalRect>,
    /// The size of the window's own geometry, without Niri's borders, where
    /// Niri reports it. Niri gives it for a tiled window as for a floating
    /// one, including where `logical_bounds` is absent because the window's
    /// place on the screen is not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logical_size: Option<LogicalSize>,
    /// Whether Niri currently manages this window outside the scrolling layout.
    #[serde(default)]
    pub is_floating: bool,
    /// Whether Waldo can truthfully represent a direct observation of this window.
    pub capture: WindowCaptureCapability,
    pub focused: bool,
    pub workspace_id: Option<WorkspaceId>,
    pub output_id: Option<OutputId>,
}

/// Source-specific direct-capture availability for one Niri window.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Serialize)]
pub struct WindowCaptureCapability {
    pub available: bool,
    pub limitation: Option<String>,
}

/// One workspace in the active Niri session.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
pub struct WorkspaceState {
    pub id: WorkspaceId,
    pub index: u8,
    pub name: Option<String>,
    pub output_id: Option<OutputId>,
    pub active: bool,
    pub focused: bool,
}

/// One Wayland global advertised by the active compositor.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
pub struct ProtocolAdvertisement {
    pub interface: String,
    pub version: u32,
}

/// Concrete environment facts gathered without enabling desktop mutation.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
pub struct CompatibilityProfile {
    pub waldo_version: String,
    pub niri_version: Option<String>,
    pub wayland_display: Option<String>,
    pub protocols: Vec<ProtocolAdvertisement>,
}

#[cfg(test)]
mod tests {
    use super::{BackendCapability, Capabilities};

    #[test]
    fn capabilities_without_x11_decode_as_unreported() {
        let expected = Capabilities::unavailable();
        let mut wire = serde_json::to_value(&expected).unwrap();
        wire.as_object_mut().unwrap().remove("x11").unwrap();
        let decoded: Capabilities = serde_json::from_value(wire).unwrap();

        assert_eq!(
            decoded,
            Capabilities {
                x11: BackendCapability::unavailable("X11 support was not reported"),
                ..expected
            }
        );
    }

    #[test]
    fn an_unimplemented_indicator_does_not_claim_an_initialisation_failure() {
        for capabilities in [
            Capabilities::unavailable(),
            Capabilities::unavailable_because("no display"),
        ] {
            let indicator = capabilities.driving_indicator;
            assert!(!indicator.available);
            assert_eq!(indicator.version, None);
            assert_eq!(
                indicator.limitation.as_deref(),
                Some("no driving-indicator backend is implemented")
            );
        }
    }
}
