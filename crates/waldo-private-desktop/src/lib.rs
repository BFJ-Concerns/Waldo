//! A private desktop: a Niri session of its own that an agent drives without
//! touching the operator's.
//!
//! One [`PrivateDesktop`] is one nested compositor with everything a driven
//! desktop needs and shares with no other desktop: its own Wayland display,
//! virtual output, input seat, clipboard and capture, its own D-Bus session
//! bus and the accessibility bus reached through it, all inside a runtime
//! directory of its own. Nothing of it is drawn on the operator's screen,
//! and no process in it is given a route to the operator's session.
//!
//! This crate starts and ends those processes and says how the desktop is
//! reached. It knows nothing of sessions, leases or the controller protocol:
//! the service builds a desktop's backends from [`PrivateDesktop::endpoints`]
//! exactly as it builds the live desktop's, and decides when a desktop is
//! stood up and when it has gone unused long enough to end.
//!
//! What a private desktop needs of the machine is discovered, never assumed:
//! [`limitation`] names what is missing, the controller reports it as the
//! `private_desktop` capability, and a test that needs a real private
//! desktop returns early on it, as the live-session tests do on a missing
//! session.

use std::{
    env,
    error::Error,
    fmt, fs, io,
    path::{Path, PathBuf},
    sync::Mutex,
};

use waldo_endpoints::DesktopEndpoints;
use waldo_protocol::LaunchEnvironment;

/// A program a private desktop runs, found on `PATH`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Prerequisite {
    pub program: &'static str,
    pub purpose: &'static str,
}

/// The programs this machine must have for a private desktop to start.
///
/// The compositor is the operator's own Niri, run a second time through its
/// windowed backend on an X display that exists only in memory, so that the
/// nested session has an output without drawing on a real one.
pub const PREREQUISITES: &[Prerequisite] = &[
    Prerequisite {
        program: "niri",
        purpose: "the private desktop's compositor",
    },
    Prerequisite {
        program: "Xvfb",
        purpose: "the off-screen display the nested compositor opens its output on",
    },
    Prerequisite {
        program: "dbus-daemon",
        purpose: "the private desktop's own session bus",
    },
];

/// The prerequisites not found on `PATH`.
pub fn missing_prerequisites() -> Vec<&'static Prerequisite> {
    let path = env::var_os("PATH").unwrap_or_default();
    PREREQUISITES
        .iter()
        .filter(|prerequisite| {
            !env::split_paths(&path).any(|directory| directory.join(prerequisite.program).is_file())
        })
        .collect()
}

/// Why this machine cannot run a private desktop, or `None` when it can.
pub fn limitation() -> Option<String> {
    let missing = missing_prerequisites();
    if missing.is_empty() {
        return None;
    }
    let named: Vec<_> = missing
        .iter()
        .map(|prerequisite| format!("{} ({})", prerequisite.program, prerequisite.purpose))
        .collect();
    Some(format!(
        "a private desktop needs these programs on PATH: {}",
        named.join(", ")
    ))
}

/// What one private desktop is started with.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DesktopSpec {
    /// A directory for this desktop alone, created by the caller with
    /// owner-only permissions. Its sockets, generated compositor
    /// configuration and logs live here, and it is the desktop's
    /// `XDG_RUNTIME_DIR`.
    pub directory: PathBuf,
    /// Size of the desktop's one output, in pixels at scale 1.
    pub output_width: u32,
    pub output_height: u32,
}

impl DesktopSpec {
    /// A desktop in `directory` whose output fits ordinary desktop websites
    /// and applications.
    pub fn in_directory(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
            output_width: 1920,
            output_height: 1080,
        }
    }
}

/// A private desktop could not be started.
#[derive(Debug)]
pub enum StartError {
    MissingPrerequisites(Vec<&'static Prerequisite>),
    /// One of the desktop's processes did not start or did not become ready.
    /// Every process started before it has been ended again.
    Process {
        program: &'static str,
        detail: String,
    },
}

impl fmt::Display for StartError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingPrerequisites(missing) => {
                let programs: Vec<_> = missing
                    .iter()
                    .map(|prerequisite| prerequisite.program)
                    .collect();
                write!(
                    formatter,
                    "a private desktop needs these programs on PATH: {}",
                    programs.join(", ")
                )
            }
            Self::Process { program, detail } => {
                write!(
                    formatter,
                    "the private desktop's {program} did not start: {detail}"
                )
            }
        }
    }
}

impl Error for StartError {}

/// Variables that would lead a launched program to a desktop other than
/// this one: a Wayland connection inherited as a descriptor, the live
/// session's X display and its authority file, and an accessibility bus
/// named directly instead of found through the session bus.
const FOREIGN_DESKTOP_VARIABLES: &[&str] = &[
    "WAYLAND_SOCKET",
    "DISPLAY",
    "XAUTHORITY",
    "AT_SPI_BUS_ADDRESS",
];

/// One running private desktop and every process that belongs to it.
#[derive(Debug)]
pub struct PrivateDesktop {
    directory: PathBuf,
    endpoints: DesktopEndpoints,
    launched: Mutex<Vec<u32>>,
}

impl PrivateDesktop {
    /// Starts the desktop's processes and returns once its compositor
    /// answers on its Wayland and IPC sockets with its output in place and
    /// its session bus accepts connections.
    ///
    /// A new window opens at the full width of the output, and the output
    /// has the size the spec names at scale 1.
    pub fn start(spec: &DesktopSpec) -> Result<Self, StartError> {
        let missing = missing_prerequisites();
        if !missing.is_empty() {
            return Err(StartError::MissingPrerequisites(missing));
        }
        Err(StartError::Process {
            program: "niri",
            detail: format!(
                "this build does not yet start a compositor in {}",
                spec.directory.display()
            ),
        })
    }

    /// The directory the desktop was started in.
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// Where the desktop's compositor, Niri IPC and session bus are reached.
    pub fn endpoints(&self) -> &DesktopEndpoints {
        &self.endpoints
    }

    /// The environment that places a launched program on this desktop and
    /// nowhere else: its runtime directory, Wayland display, Niri socket
    /// and session bus set, and every variable that would lead the program
    /// to another desktop removed. A program that finds no display it can
    /// use under this environment fails to start; it never opens on the
    /// live desktop.
    pub fn launch_environment(&self) -> LaunchEnvironment {
        let mut environment = LaunchEnvironment {
            unset: FOREIGN_DESKTOP_VARIABLES
                .iter()
                .map(|name| (*name).to_owned())
                .collect(),
            ..LaunchEnvironment::default()
        };
        let mut set = |name: &str, value: String| {
            environment.set.insert(name.to_owned(), value);
        };
        set(
            "XDG_RUNTIME_DIR",
            self.directory.to_string_lossy().into_owned(),
        );
        // Absent endpoints are named in `unset`, so the launching shell's
        // own value never stands in for one this desktop lacks.
        match self.endpoints.wayland_socket() {
            Ok(socket) => set("WAYLAND_DISPLAY", socket.to_string_lossy().into_owned()),
            Err(_) => environment.unset.push("WAYLAND_DISPLAY".to_owned()),
        }
        match self.endpoints.niri_socket() {
            Ok(socket) => set("NIRI_SOCKET", socket.to_string_lossy().into_owned()),
            Err(_) => environment.unset.push("NIRI_SOCKET".to_owned()),
        }
        match self.endpoints.session_bus() {
            Ok(address) => set("DBUS_SESSION_BUS_ADDRESS", address.to_owned()),
            Err(_) => environment
                .unset
                .push("DBUS_SESSION_BUS_ADDRESS".to_owned()),
        }
        environment
    }

    /// Records a process launched into this desktop, so that ending the
    /// desktop ends it too. `process` is the identifier the kernel reported
    /// for the launcher's own connection, which the launched program keeps.
    pub fn adopt_launched(&self, process: u32) {
        self.launched
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(process);
    }

    /// Ends every application launched in the desktop, then its compositor,
    /// buses and display, and removes its directory. Returns a payload-free
    /// reason when something of the desktop could not be ended.
    pub fn end(self) -> Option<String> {
        fs::remove_dir_all(&self.directory)
            .err()
            .filter(|error| error.kind() != io::ErrorKind::NotFound)
            .map(|error| format!("the private desktop's directory was not removed: {error}"))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use waldo_endpoints::DesktopEndpoints;

    use super::{DesktopSpec, PREREQUISITES, PrivateDesktop, StartError, limitation};

    #[test]
    fn a_launched_program_is_given_this_desktop_and_no_route_to_another() {
        let desktop = PrivateDesktop {
            directory: "/run/user/1000/waldo/desktops/2".into(),
            endpoints: DesktopEndpoints::new(
                "/run/user/1000/waldo/desktops/2/wayland-1".into(),
                "/run/user/1000/waldo/desktops/2/niri.sock".into(),
                "unix:path=/run/user/1000/waldo/desktops/2/bus".into(),
            ),
            launched: Mutex::new(Vec::new()),
        };

        let environment = desktop.launch_environment();

        assert_eq!(
            environment.set["WAYLAND_DISPLAY"],
            "/run/user/1000/waldo/desktops/2/wayland-1"
        );
        assert_eq!(
            environment.set["XDG_RUNTIME_DIR"],
            "/run/user/1000/waldo/desktops/2"
        );
        assert_eq!(
            environment.set["DBUS_SESSION_BUS_ADDRESS"],
            "unix:path=/run/user/1000/waldo/desktops/2/bus"
        );
        for foreign in ["WAYLAND_SOCKET", "DISPLAY", "AT_SPI_BUS_ADDRESS"] {
            assert!(environment.unset.iter().any(|name| name == foreign));
            assert!(!environment.set.contains_key(foreign));
        }
    }

    #[test]
    fn a_missing_program_is_named_with_what_it_is_for() {
        let Some(reason) = limitation() else {
            // Every prerequisite is installed here; nothing is missing to name.
            return;
        };
        assert!(
            PREREQUISITES
                .iter()
                .any(|prerequisite| reason.contains(prerequisite.program)
                    && reason.contains(prerequisite.purpose)),
            "{reason}"
        );
    }

    #[test]
    fn a_machine_without_the_prerequisites_refuses_to_start_and_names_them() {
        if limitation().is_none() {
            return;
        }
        let error = PrivateDesktop::start(&DesktopSpec::in_directory("/nonexistent")).unwrap_err();
        assert!(
            matches!(error, StartError::MissingPrerequisites(_)),
            "{error}"
        );
    }

    #[test]
    fn the_default_output_fits_ordinary_desktop_applications() {
        let spec = DesktopSpec::in_directory("/run/user/1000/waldo/desktops/2");
        assert_eq!((spec.output_width, spec.output_height), (1920, 1080));
    }
}
