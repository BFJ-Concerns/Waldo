use std::{
    collections::HashMap,
    io::BufReader,
    os::unix::net::UnixStream,
    path::Path,
    time::{Duration, Instant},
};

use niri_ipc::{KeyboardLayouts, Output, Request, Response, Window, Workspace};
use waldo_endpoints::{DesktopEndpoints, connect_local_socket};
use waldo_protocol::{
    BackendCapability, Capabilities, CompatibilityProfile, OutputId, OutputState,
    ProtocolAdvertisement, WindowId, WindowState, WorkspaceState,
};

use crate::{InspectionError, convert, ipc, wayland_registry};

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

    /// How many of the snapshot's windows are served by the process that
    /// serves `window`, `window` included; none where Niri does not report
    /// its process.
    pub fn windows_of_process(&self, window: &WindowState) -> usize {
        window.pid.map_or(0, |pid| {
            self.windows
                .iter()
                .filter(|other| other.pid == Some(pid))
                .count()
        })
    }

    /// Whether `window` is on the workspace `output` shows now. Niri does
    /// not report where a tiled window is within its workspace's view, so
    /// one scrolled out of that view, or covered by another window, still
    /// counts as shown.
    pub fn shows(&self, window: &WindowState, output: &OutputId) -> bool {
        window.workspace_id.is_some_and(|workspace_id| {
            self.workspaces.iter().any(|workspace| {
                workspace.id == workspace_id
                    && workspace.active
                    && workspace.output_id.as_ref() == Some(output)
            })
        })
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
        let message = ipc::encode_request(&request)?;
        ipc::write_request(self.stream.get_mut(), &message, self.deadline)?;
        ipc::read_reply(&mut self.stream, self.deadline)?.map_err(InspectionError::NiriReply)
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
    use std::{
        io::{self, BufRead, Write},
        os::unix::net::UnixListener,
    };

    use waldo_endpoints::scripted_compositor::ScriptedCompositor;

    use super::*;

    const VERSION_REPLY: &[u8] = b"{\"Ok\":{\"Version\":\"fixture\"}}\n";
    const OUTPUTS_REPLY: &[u8] = b"{\"Ok\":{\"Outputs\":{}}}\n";

    /// How long after its deadline a reply that must be refused comes: past
    /// the kernel's own lateness in ending a read, and halfway to the end of
    /// a budget begun again at half time.
    const LATE: Duration = Duration::from_millis(500);

    /// Reads one request, and answers it with `reply` at `answer_at`.
    fn answer(peer: &mut BufReader<UnixStream>, reply: &[u8], answer_at: Instant) {
        let mut request = String::new();
        peer.read_line(&mut request).unwrap();
        assert!(!request.is_empty(), "the client sent no request");
        std::thread::sleep(answer_at.saturating_duration_since(Instant::now()));
        // A client that has given up may have closed its end.
        let _ = peer.get_mut().write_all(reply);
    }

    fn assert_ipc_deadline<T: std::fmt::Debug>(result: Result<T, InspectionError>) {
        assert!(
            matches!(
                &result,
                Err(InspectionError::NiriIo(error)) if error.kind() == io::ErrorKind::TimedOut
            ),
            "{result:?}"
        );
    }

    #[test]
    fn a_later_reply_cannot_restart_the_inspection_deadline() {
        let (client, server) = UnixStream::pair().unwrap();
        let deadline = Instant::now() + INSPECTION_TIMEOUT;
        // The first answer takes half the budget. The second request goes
        // out in what is left and is answered after it, but within a budget
        // begun again for that reply.
        let peer = std::thread::spawn(move || {
            let mut server = BufReader::new(server);
            answer(
                &mut server,
                VERSION_REPLY,
                deadline - INSPECTION_TIMEOUT / 2,
            );
            answer(&mut server, OUTPUTS_REPLY, deadline + LATE);
        });
        let mut socket = InspectSocket {
            stream: BufReader::new(client),
            deadline,
        };
        assert_eq!(
            response_version(socket.send(Request::Version).unwrap()).unwrap(),
            "fixture"
        );
        assert_ipc_deadline(socket.send(Request::Outputs));
        drop(socket);
        peer.join().unwrap();
    }

    #[test]
    fn an_inspection_has_one_budget_for_the_registry_the_connection_and_every_reply() {
        let directory =
            nix::unistd::mkdtemp(&std::env::temp_dir().join("waldo-inspect-XXXXXX")).unwrap();
        let (display, niri) = (directory.join("wayland-0"), directory.join("niri.sock"));
        let wayland = UnixListener::bind(&display).unwrap();
        let ipc = UnixListener::bind(&niri).unwrap();
        let peer = std::thread::spawn(move || {
            let patience = Duration::from_secs(30);
            let (stream, _) = wayland.accept().unwrap();
            // The budget began before the client connected, so it has ended
            // by the later of these answers. One begun after the registry
            // was read would have half of it left.
            let connected = Instant::now();
            let mut compositor = ScriptedCompositor::on(stream, patience).unwrap();
            let registry = compositor.read_until_sync().unwrap();
            std::thread::sleep(INSPECTION_TIMEOUT / 2);
            compositor.done(&registry).unwrap();
            let (stream, _) = ipc.accept().unwrap();
            stream.set_read_timeout(Some(patience)).unwrap();
            let mut server = BufReader::new(stream);
            answer(&mut server, VERSION_REPLY, Instant::now());
            answer(
                &mut server,
                OUTPUTS_REPLY,
                connected + INSPECTION_TIMEOUT + LATE,
            );
        });
        let result = NiriInspector::new(DesktopEndpoints::new(
            display.clone(),
            niri.clone(),
            String::new(),
        ))
        .inspect(false);
        // Ends an accept the client never came to, so that the peer reports
        // it rather than waits on.
        drop((UnixStream::connect(&display), UnixStream::connect(&niri)));
        let answered = peer.join();
        std::fs::remove_dir_all(directory).unwrap();
        assert_ipc_deadline(result);
        answered.unwrap();
    }

    #[test]
    fn a_reply_trickled_in_fragments_ends_at_the_deadline() {
        let (client, mut server) = UnixStream::pair().unwrap();
        let deadline = Instant::now() + Duration::from_millis(200);
        let mut socket = InspectSocket {
            stream: BufReader::new(client),
            deadline,
        };
        // A whole reply, one byte every 40 milliseconds: about a second,
        // each fragment well inside the time left. A deadline begun again at
        // each fragment would let the reply finish.
        let trickle = std::thread::spawn(move || {
            for byte in b"{\"Ok\":{\"Version\":\"fixture\"}}\n" {
                std::thread::sleep(Duration::from_millis(40));
                if server.write_all(&[*byte]).is_err() {
                    break;
                }
            }
        });
        let result = socket.send(Request::Version);
        drop(socket);
        trickle.join().unwrap();
        assert!(
            matches!(
                &result,
                Err(InspectionError::NiriIo(error)) if error.kind() == io::ErrorKind::TimedOut
            ),
            "{result:?}"
        );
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

#[cfg(test)]
mod snapshot_tests {
    use waldo_protocol::{
        OutputId, WindowCaptureCapability, WindowId, WindowState, WorkspaceId, WorkspaceState,
    };

    use super::NiriSnapshot;

    fn window(id: &str, pid: Option<u32>) -> WindowState {
        WindowState {
            id: WindowId(id.into()),
            title: None,
            application_id: None,
            pid,
            logical_bounds: None,
            logical_size: None,
            is_floating: false,
            capture: WindowCaptureCapability::default(),
            focused: false,
            workspace_id: None,
            output_id: None,
        }
    }

    #[test]
    fn the_windows_of_a_process_are_those_its_process_serves() {
        let mut snapshot = NiriSnapshot::unavailable("test");
        snapshot.windows = vec![
            window("1", Some(42)),
            window("2", Some(43)),
            window("3", Some(42)),
            window("4", None),
        ];
        assert_eq!(snapshot.windows_of_process(&snapshot.windows[0]), 2);
        assert_eq!(snapshot.windows_of_process(&snapshot.windows[1]), 1);
        assert_eq!(snapshot.windows_of_process(&snapshot.windows[3]), 0);
    }

    #[test]
    fn an_output_shows_the_windows_of_its_active_workspace_alone() {
        let workspace = |id, output: &str, active| WorkspaceState {
            id: WorkspaceId::new(id),
            index: 1,
            name: None,
            output_id: Some(OutputId(output.into())),
            active,
            focused: false,
        };
        let on = |id| WindowState {
            workspace_id: Some(WorkspaceId::new(id)),
            ..window("1", None)
        };
        let mut snapshot = NiriSnapshot::unavailable("test");
        snapshot.workspaces = vec![
            workspace(1, "DP-1", true),
            workspace(2, "DP-1", false),
            workspace(3, "DP-2", true),
        ];
        let output = OutputId("DP-1".into());
        assert!(snapshot.shows(&on(1), &output));
        assert!(!snapshot.shows(&on(2), &output));
        assert!(!snapshot.shows(&on(3), &output));
        assert!(!snapshot.shows(&window("1", None), &output));
    }
}
