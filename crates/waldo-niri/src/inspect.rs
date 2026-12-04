use std::{
    collections::HashMap,
    io::{self, BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::Path,
    time::{Duration, Instant},
};

use niri_ipc::{KeyboardLayouts, Output, Request, Response, Window, Workspace};
use waldo_endpoints::{DesktopEndpoints, connect_local_socket};
use waldo_protocol::{
    BackendCapability, Capabilities, CompatibilityProfile, OutputState, ProtocolAdvertisement,
    WindowId, WindowState, WorkspaceState,
};

use crate::{InspectionError, convert, wayland_registry};

const INSPECTION_TIMEOUT: Duration = Duration::from_secs(2);

/// A coherent-enough read-only snapshot for controller diagnostics.
#[derive(Clone, Debug, PartialEq)]
pub struct NiriSnapshot {
    pub capabilities: Capabilities,
    pub profile: CompatibilityProfile,
    pub outputs: Vec<OutputState>,
    pub workspaces: Vec<WorkspaceState>,
    pub windows: Vec<WindowState>,
    pub focused_window: Option<WindowId>,
    pub keyboard_layouts: Vec<String>,
    pub active_keyboard_layout: Option<String>,
}

impl NiriSnapshot {
    pub fn unavailable(reason: impl Into<String>) -> Self {
        let reason = reason.into();
        let mut capabilities = Capabilities::unavailable();
        capabilities.niri_ipc = BackendCapability::unavailable(reason);
        Self {
            capabilities,
            profile: CompatibilityProfile {
                waldo_version: env!("CARGO_PKG_VERSION").to_owned(),
                niri_version: None,
                wayland_display: None,
                protocols: Vec::new(),
            },
            outputs: Vec::new(),
            workspaces: Vec::new(),
            windows: Vec::new(),
            focused_window: None,
            keyboard_layouts: Vec::new(),
            active_keyboard_layout: None,
        }
    }
}

/// The compositor's active keyboard layout: its group index into the
/// keymap and its name, as Niri reports them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveKeyboardLayout {
    pub index: u32,
    pub name: Option<String>,
}

/// Reads just the keyboard layouts from one desktop's Niri, cheaply enough
/// to run before every keyboard action.
pub fn active_keyboard_layout(
    endpoints: &DesktopEndpoints,
) -> Result<ActiveKeyboardLayout, InspectionError> {
    let mut socket = InspectSocket::connect(endpoints, Instant::now() + INSPECTION_TIMEOUT)?;
    let keyboard = response_keyboard(socket.send(Request::KeyboardLayouts)?)?;
    let index = u32::from(keyboard.current_idx);
    Ok(ActiveKeyboardLayout {
        name: keyboard.names.get(index as usize).cloned(),
        index,
    })
}

/// Reads one logical output within the private desktop's readiness deadline.
pub fn read_output_geometry(
    path: &Path,
    deadline: Instant,
) -> Result<Option<(u32, u32, f64)>, InspectionError> {
    let mut socket = InspectSocket::connect_path(path, deadline)?;
    let outputs = response_outputs(socket.send(Request::Outputs)?)?;
    Ok(outputs.values().find_map(|output| {
        let logical = output.logical?;
        Some((logical.width, logical.height, logical.scale))
    }))
}

/// Read-only desktop discovery seam used by the controller service.
pub trait SessionInspector: Send + Sync {
    fn inspect(&self, include_windows: bool) -> Result<NiriSnapshot, InspectionError>;

    /// Reads the currently focused window for input dispatch.
    fn focused_window(&self) -> Result<Option<WindowId>, InspectionError> {
        Ok(self.inspect(false)?.focused_window)
    }

    /// Inspects the live desktop for Query, including its current X11 support.
    fn inspect_for_query(&self, include_windows: bool) -> Result<NiriSnapshot, InspectionError> {
        self.inspect(include_windows)
    }
}

/// Direct inspector for one desktop's Niri IPC socket and Wayland registry.
#[derive(Clone, Debug)]
pub struct NiriInspector {
    endpoints: DesktopEndpoints,
}

impl NiriInspector {
    /// An inspector for the desktop reached at `endpoints`, and no other.
    pub fn new(endpoints: DesktopEndpoints) -> Self {
        Self { endpoints }
    }

    pub fn inspect(&self, include_windows: bool) -> Result<NiriSnapshot, InspectionError> {
        let deadline = Instant::now() + INSPECTION_TIMEOUT;
        let protocols = wayland_registry::advertised_protocols(&self.endpoints, deadline)?;
        let mut socket = InspectSocket::connect(&self.endpoints, deadline)?;
        let version = response_version(socket.send(Request::Version)?)?;
        let raw_outputs = response_outputs(socket.send(Request::Outputs)?)?;
        let raw_workspaces = response_workspaces(socket.send(Request::Workspaces)?)?;
        let focused_output = response_focused_output(socket.send(Request::FocusedOutput)?)?;
        let focused_window = response_focused_window(socket.send(Request::FocusedWindow)?)?;
        let keyboard = response_keyboard(socket.send(Request::KeyboardLayouts)?)?;
        let raw_windows = if include_windows {
            response_windows(socket.send(Request::Windows)?)?
        } else {
            Vec::new()
        };

        let focused_output_name = focused_output.as_ref().map(|output| output.name.as_str());
        let outputs = convert::outputs(raw_outputs, focused_output_name);
        let workspaces = convert::workspaces(&raw_workspaces);
        let focused_window = focused_window.map(|window| WindowId(window.id.to_string()));
        let windows = convert::windows(raw_windows, &raw_workspaces, &outputs);
        let active_keyboard_layout = keyboard
            .names
            .get(usize::from(keyboard.current_idx))
            .cloned();

        Ok(NiriSnapshot {
            capabilities: discovered_capabilities(&version, &protocols),
            profile: CompatibilityProfile {
                waldo_version: env!("CARGO_PKG_VERSION").to_owned(),
                niri_version: Some(version),
                wayland_display: self
                    .endpoints
                    .wayland_socket()
                    .ok()
                    .and_then(|socket| socket.file_name())
                    .map(|name| name.to_string_lossy().into_owned()),
                protocols,
            },
            outputs,
            workspaces,
            windows,
            focused_window,
            keyboard_layouts: keyboard.names,
            active_keyboard_layout,
        })
    }
}

impl SessionInspector for NiriInspector {
    fn focused_window(&self) -> Result<Option<WindowId>, InspectionError> {
        let mut socket =
            InspectSocket::connect(&self.endpoints, Instant::now() + INSPECTION_TIMEOUT)?;
        Ok(
            response_focused_window(socket.send(Request::FocusedWindow)?)?
                .map(|window| WindowId(window.id.to_string())),
        )
    }

    fn inspect(&self, include_windows: bool) -> Result<NiriSnapshot, InspectionError> {
        Self::inspect(self, include_windows)
    }

    fn inspect_for_query(&self, include_windows: bool) -> Result<NiriSnapshot, InspectionError> {
        let mut snapshot = self.inspect(include_windows)?;
        snapshot.capabilities.x11 = match self.endpoints.niri_x11_display() {
            Ok(Some(_)) => BackendCapability {
                available: true,
                version: None,
                limitation: None,
            },
            Ok(None) => BackendCapability::unavailable(
                "Niri has no X11 listener for this desktop; it needs xwayland-satellite with on-demand activation support",
            ),
            Err(error) => BackendCapability::unavailable(format!(
                "could not discover Niri's X11 display: {error}"
            )),
        };
        Ok(snapshot)
    }
}

/// Deterministic inspector for transport tests without a desktop session.
#[derive(Clone, Debug)]
pub struct UnavailableInspector {
    reason: String,
}

impl UnavailableInspector {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl SessionInspector for UnavailableInspector {
    fn inspect(&self, _include_windows: bool) -> Result<NiriSnapshot, InspectionError> {
        Ok(NiriSnapshot::unavailable(self.reason.clone()))
    }
}

struct InspectSocket {
    stream: BufReader<UnixStream>,
    deadline: Instant,
}

impl InspectSocket {
    fn connect(endpoints: &DesktopEndpoints, deadline: Instant) -> Result<Self, InspectionError> {
        let path = endpoints
            .niri_socket()
            .map_err(|_| InspectionError::NiriSocketUnknown)?;
        Self::connect_path(path, deadline)
    }

    fn connect_path(path: &Path, deadline: Instant) -> Result<Self, InspectionError> {
        Ok(Self {
            stream: BufReader::new(connect_local_socket(path, deadline)?),
            deadline,
        })
    }

    fn send(&mut self, request: Request) -> Result<Response, InspectionError> {
        let mut message = serde_json::to_vec(&request).map_err(io::Error::from)?;
        message.push(b'\n');
        let mut pending = message.as_slice();
        while !pending.is_empty() {
            let stream = self.stream.get_mut();
            stream.set_write_timeout(Some(remaining(self.deadline)?))?;
            match stream.write(pending) {
                Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero).into()),
                Ok(count) => pending = &pending[count..],
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(reply_io(error).into()),
            }
        }

        let mut reply = Vec::new();
        loop {
            self.stream
                .get_ref()
                .set_read_timeout(Some(remaining(self.deadline)?))?;
            let bytes = match self.stream.fill_buf() {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => result.map_err(reply_io)?,
            };
            if bytes.is_empty() {
                break;
            }
            let newline = bytes.iter().position(|byte| *byte == b'\n');
            let length = newline.map_or(bytes.len(), |end| end + 1);
            if reply.len() + length > 1024 * 1024 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Niri inspection reply exceeds 1 MiB",
                )
                .into());
            }
            reply.extend_from_slice(&bytes[..length]);
            self.stream.consume(length);
            if newline.is_some() {
                break;
            }
        }
        let response: niri_ipc::Reply = serde_json::from_slice(&reply).map_err(io::Error::from)?;
        response.map_err(InspectionError::NiriReply)
    }
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(reply_io(io::ErrorKind::TimedOut.into()));
    }
    Ok(remaining)
}

fn reply_io(error: io::Error) -> io::Error {
    match error.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => io::Error::new(
            io::ErrorKind::TimedOut,
            "Niri inspection reply deadline elapsed",
        ),
        _ => error,
    }
}

fn response_version(response: Response) -> Result<String, InspectionError> {
    match response {
        Response::Version(value) => Ok(value),
        _ => Err(InspectionError::UnexpectedNiriReply("version")),
    }
}

fn response_outputs(response: Response) -> Result<HashMap<String, Output>, InspectionError> {
    match response {
        Response::Outputs(value) => Ok(value),
        _ => Err(InspectionError::UnexpectedNiriReply("outputs")),
    }
}

fn response_workspaces(response: Response) -> Result<Vec<Workspace>, InspectionError> {
    match response {
        Response::Workspaces(value) => Ok(value),
        _ => Err(InspectionError::UnexpectedNiriReply("workspaces")),
    }
}

fn response_windows(response: Response) -> Result<Vec<Window>, InspectionError> {
    match response {
        Response::Windows(value) => Ok(value),
        _ => Err(InspectionError::UnexpectedNiriReply("windows")),
    }
}

fn response_focused_output(response: Response) -> Result<Option<Output>, InspectionError> {
    match response {
        Response::FocusedOutput(value) => Ok(value),
        _ => Err(InspectionError::UnexpectedNiriReply("focused output")),
    }
}

fn response_focused_window(response: Response) -> Result<Option<Window>, InspectionError> {
    match response {
        Response::FocusedWindow(value) => Ok(value),
        _ => Err(InspectionError::UnexpectedNiriReply("focused window")),
    }
}

fn response_keyboard(response: Response) -> Result<KeyboardLayouts, InspectionError> {
    match response {
        Response::KeyboardLayouts(value) => Ok(value),
        _ => Err(InspectionError::UnexpectedNiriReply("keyboard layouts")),
    }
}

fn discovered_capabilities(version: &str, protocols: &[ProtocolAdvertisement]) -> Capabilities {
    let advertised = |interface: &str| {
        protocols
            .iter()
            .find(|protocol| protocol.interface == interface)
            .map(|protocol| protocol.version.to_string())
    };
    let pending = |interface: &str, backend: &str| match advertised(interface) {
        Some(version) => BackendCapability {
            available: false,
            version: Some(version),
            limitation: Some(format!("protocol advertised; {backend} is not initialised")),
        },
        None => BackendCapability::unavailable(format!("{interface} is not advertised")),
    };

    Capabilities {
        screencopy: pending("zwlr_screencopy_manager_v1", "capture backend"),
        virtual_pointer: pending("zwlr_virtual_pointer_manager_v1", "pointer backend"),
        virtual_keyboard: pending("zwp_virtual_keyboard_manager_v1", "keyboard backend"),
        niri_ipc: BackendCapability {
            available: true,
            version: Some(version.to_owned()),
            limitation: None,
        },
        accessibility: BackendCapability::unavailable("AT-SPI has not been probed"),
        clipboard: pending("zwlr_data_control_manager_v1", "clipboard backend"),
        private_desktop: BackendCapability::unavailable(
            "reported by the controller, not by a desktop's inspection",
        ),
        x11: BackendCapability::unavailable("X11 support has not been probed"),
        physical_input_detection: BackendCapability::unavailable(
            "physical device distinction has not been verified",
        ),
        driving_indicator: BackendCapability::unavailable(
            "no driving-indicator backend is implemented",
        ),
    }
}

#[cfg(test)]
mod capability_tests {
    use super::{ProtocolAdvertisement, discovered_capabilities};

    #[test]
    fn layer_shell_advertisement_does_not_imply_an_indicator_backend() {
        for protocols in [
            vec![],
            vec![ProtocolAdvertisement {
                interface: "zwlr_layer_shell_v1".into(),
                version: 1,
            }],
        ] {
            let indicator = discovered_capabilities("test", &protocols).driving_indicator;
            assert!(!indicator.available);
            assert_eq!(indicator.version, None);
            assert_eq!(
                indicator.limitation.as_deref(),
                Some("no driving-indicator backend is implemented")
            );
        }
    }
}

#[cfg(test)]
mod ipc_tests {
    use super::*;

    #[test]
    fn a_later_reply_cannot_restart_the_inspection_deadline() {
        let (client, mut server) = UnixStream::pair().unwrap();
        server
            .write_all(b"{\"Ok\":{\"Version\":\"fixture\"}}\n")
            .unwrap();
        let deadline = Instant::now() + Duration::from_millis(200);
        let mut socket = InspectSocket {
            stream: BufReader::new(client),
            deadline,
        };
        assert_eq!(
            response_version(socket.send(Request::Version).unwrap()).unwrap(),
            "fixture"
        );

        // The next request goes out in time; its reply comes after the
        // deadline.
        let late = std::thread::spawn(move || {
            std::thread::sleep(
                (deadline + Duration::from_millis(100)).saturating_duration_since(Instant::now()),
            );
            let _ = server.write_all(b"{\"Ok\":{\"Outputs\":{}}}\n");
            server
        });
        let result = socket.send(Request::Outputs);
        let finished = Instant::now();
        drop(late.join().unwrap());
        assert!(
            matches!(
                &result,
                Err(InspectionError::NiriIo(error)) if error.kind() == io::ErrorKind::TimedOut
            ),
            "{result:?}"
        );
        assert!(finished < deadline + Duration::from_millis(100));
    }

    #[test]
    fn a_reply_trickled_in_fragments_ends_at_the_deadline() {
        let (client, mut server) = UnixStream::pair().unwrap();
        let started = Instant::now();
        let deadline = started + Duration::from_millis(200);
        let mut socket = InspectSocket {
            stream: BufReader::new(client),
            deadline,
        };
        // A whole reply, one byte every 40 milliseconds: about a second,
        // each fragment well inside the time left.
        let trickle = std::thread::spawn(move || {
            for byte in b"{\"Ok\":{\"Version\":\"fixture\"}}\n" {
                std::thread::sleep(Duration::from_millis(40));
                if server.write_all(&[*byte]).is_err() {
                    break;
                }
            }
        });
        let result = socket.send(Request::Version);
        let took = started.elapsed();
        drop(socket);
        trickle.join().unwrap();
        assert!(
            matches!(
                &result,
                Err(InspectionError::NiriIo(error)) if error.kind() == io::ErrorKind::TimedOut
            ),
            "{result:?}"
        );
        assert!(took < Duration::from_millis(500), "took {took:?}");
    }

    #[test]
    fn inspection_times_out_on_an_unfinished_ipc_reply() {
        let (client, mut server) = UnixStream::pair().unwrap();
        server.write_all(b"{\"Ok\":").unwrap();
        let mut socket = InspectSocket {
            stream: BufReader::new(client),
            deadline: Instant::now() + Duration::from_millis(30),
        };

        assert!(matches!(
            socket.send(Request::Version),
            Err(InspectionError::NiriIo(error)) if error.kind() == io::ErrorKind::TimedOut
        ));
    }
}
