//! Where one desktop's services are reached.
//!
//! Waldo serves several desktops from one process: the operator's live
//! desktop and each private desktop beside it. A backend therefore never
//! finds its compositor, Niri or D-Bus through the process environment,
//! which names one desktop only — the live one. It is constructed with the
//! [`DesktopEndpoints`] of the desktop it serves and reaches nothing else,
//! so a backend built for a private desktop has no route to the operator's
//! pointer, focus or clipboard.
//!
//! The process environment is read in exactly one place,
//! [`DesktopEndpoints::from_process_environment`], which describes the live
//! desktop. A test in this crate fails when any other backend source reads
//! it.
//!
//! The waits on those connections that end at a deadline are here too, one
//! for the backends to share: [`deadline`] for any descriptor, and
//! [`wayland_wait`] and [`X11DeadlineStream`] on top of it.

use std::{
    env,
    error::Error,
    ffi::OsString,
    fmt, io,
    os::{fd::AsRawFd, unix::net::UnixStream},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use nix::sys::socket::{AddressFamily, SockFlag, SockType, UnixAddr, connect, socket};
use wayland_client::Connection;

pub mod deadline;
#[cfg(feature = "scripted-compositor")]
pub mod scripted_compositor;
pub mod wayland_wait;
mod x11;
mod x11_deadline;

pub use x11_deadline::X11DeadlineStream;

/// The addresses of one desktop's compositor, Niri IPC and session bus.
///
/// An address is absent when the desktop does not offer that service — a
/// process started outside a graphical session has no live Wayland socket —
/// and the backend that needs it reports that as its own limitation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DesktopEndpoints {
    wayland_socket: Option<PathBuf>,
    niri_socket: Option<PathBuf>,
    session_bus: Option<String>,
}

/// A service the desktop's endpoints do not name.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MissingEndpoint {
    WaylandSocket,
    NiriSocket,
    SessionBus,
}

impl fmt::Display for MissingEndpoint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::WaylandSocket => "no Wayland socket is known for this desktop",
            Self::NiriSocket => "no Niri IPC socket is known for this desktop",
            Self::SessionBus => "no D-Bus session bus is known for this desktop",
        })
    }
}

impl Error for MissingEndpoint {}

/// A desktop's compositor could not be reached.
#[derive(Debug)]
pub enum WaylandConnectError {
    Missing(MissingEndpoint),
    Socket { path: PathBuf, error: io::Error },
    Handshake(wayland_client::ConnectError),
}

impl fmt::Display for WaylandConnectError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(missing) => missing.fmt(formatter),
            Self::Socket { path, error } => {
                write!(formatter, "connect to {}: {error}", path.display())
            }
            Self::Handshake(error) => error.fmt(formatter),
        }
    }
}

impl Error for WaylandConnectError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Missing(missing) => Some(missing),
            Self::Socket { error, .. } => Some(error),
            Self::Handshake(error) => Some(error),
        }
    }
}

impl DesktopEndpoints {
    /// The endpoints of a desktop whose services the caller started, each
    /// at an address the caller knows.
    pub fn new(wayland_socket: PathBuf, niri_socket: PathBuf, session_bus: String) -> Self {
        Self {
            wayland_socket: Some(wayland_socket),
            niri_socket: Some(niri_socket),
            session_bus: Some(session_bus),
        }
    }

    /// The live desktop: the session this process was started in.
    pub fn from_process_environment() -> Self {
        Self::from_variables(|name| env::var_os(name))
    }

    /// Resolves the session variables as the libraries that read them do:
    /// a relative `WAYLAND_DISPLAY` names a socket in `XDG_RUNTIME_DIR`, and
    /// a session with no bus address uses the bus in its runtime directory.
    fn from_variables(variable: impl Fn(&str) -> Option<OsString>) -> Self {
        let present = |name: &str| variable(name).filter(|value| !value.is_empty());
        let runtime_directory = present("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute());
        let wayland_socket = present("WAYLAND_DISPLAY")
            .map(PathBuf::from)
            .and_then(|display| {
                if display.is_absolute() {
                    Some(display)
                } else {
                    runtime_directory
                        .as_ref()
                        .map(|runtime| runtime.join(display))
                }
            });
        let session_bus = present("DBUS_SESSION_BUS_ADDRESS")
            .and_then(|address| address.into_string().ok())
            .or_else(|| {
                let bus = runtime_directory.as_ref()?.join("bus");
                Some(format!("unix:path={}", bus.to_str()?))
            });
        Self {
            wayland_socket,
            niri_socket: present("NIRI_SOCKET").map(PathBuf::from),
            session_bus,
        }
    }

    /// The compositor's Wayland socket.
    pub fn wayland_socket(&self) -> Result<&Path, MissingEndpoint> {
        self.wayland_socket
            .as_deref()
            .ok_or(MissingEndpoint::WaylandSocket)
    }

    /// Niri's IPC socket.
    pub fn niri_socket(&self) -> Result<&Path, MissingEndpoint> {
        self.niri_socket
            .as_deref()
            .ok_or(MissingEndpoint::NiriSocket)
    }

    /// The address of the desktop's D-Bus session bus, through which its
    /// accessibility bus is found.
    pub fn session_bus(&self) -> Result<&str, MissingEndpoint> {
        self.session_bus
            .as_deref()
            .ok_or(MissingEndpoint::SessionBus)
    }

    /// Opens a client connection to this desktop's compositor.
    pub fn connect_wayland(&self) -> Result<Connection, WaylandConnectError> {
        self.connect_wayland_until(Instant::now() + LOCAL_CONNECT_TIMEOUT)
    }

    /// Opens a compositor connection within the caller's exchange deadline.
    pub fn connect_wayland_until(
        &self,
        deadline: Instant,
    ) -> Result<Connection, WaylandConnectError> {
        self.connect_wayland_while(deadline, |_| true)
    }

    /// Opens a compositor connection while the caller still needs it.
    pub fn connect_wayland_while(
        &self,
        deadline: Instant,
        keep_waiting: impl FnMut(bool) -> bool,
    ) -> Result<Connection, WaylandConnectError> {
        let path = self
            .wayland_socket()
            .map_err(WaylandConnectError::Missing)?;
        let stream = connect_local_socket_while(path, deadline, keep_waiting).map_err(|error| {
            WaylandConnectError::Socket {
                path: path.to_owned(),
                error,
            }
        })?;
        Connection::from_socket(stream).map_err(WaylandConnectError::Handshake)
    }
}

const LOCAL_CONNECT_TIMEOUT: Duration = Duration::from_millis(250);

/// Retry a full local accept queue until the caller's deadline. The
/// returned stream is blocking so callers can choose how to read replies.
pub fn connect_local_socket(path: &Path, deadline: Instant) -> io::Result<UnixStream> {
    connect_local_socket_while(path, deadline, |_| true)
}

/// Like [`connect_local_socket`], checking before each attempt whether the
/// caller still needs the connection. The check receives true after a full
/// queue has delayed the connection. Refusal returns `Interrupted`.
pub fn connect_local_socket_while(
    path: &Path,
    deadline: Instant,
    mut keep_waiting: impl FnMut(bool) -> bool,
) -> io::Result<UnixStream> {
    let address = UnixAddr::new(path)?;
    let fd = socket(
        AddressFamily::Unix,
        SockType::Stream,
        SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK,
        None,
    )?;
    let mut waited = false;
    loop {
        if !keep_waiting(waited) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "local socket connect cancelled",
            ));
        }
        let remaining = deadline::time_left(deadline, "local socket connect deadline elapsed")?;
        match connect(fd.as_raw_fd(), &address) {
            Ok(()) => break,
            Err(nix::errno::Errno::EAGAIN) => {
                waited = true;
                thread::sleep(remaining.min(Duration::from_millis(5)));
            }
            Err(nix::errno::Errno::EINTR) => continue,
            Err(error) => return Err(error.into()),
        }
    }
    let stream = UnixStream::from(fd);
    stream.set_nonblocking(false)?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use std::{
        env,
        ffi::OsString,
        fs,
        os::unix::net::UnixListener,
        path::Path,
        time::{Duration, Instant},
    };

    use nix::sys::socket::{Backlog, listen};

    use super::{
        DesktopEndpoints, MissingEndpoint, connect_local_socket, connect_local_socket_while,
    };

    #[test]
    fn connecting_retries_a_full_accept_queue_until_the_deadline() {
        let root = nix::unistd::mkdtemp(&env::temp_dir().join("waldo-queue-XXXXXX")).unwrap();
        let path = root.join("desktop.sock");
        let listener = UnixListener::bind(&path).unwrap();
        listen(&listener, Backlog::new(0).unwrap()).unwrap();
        let _waiting =
            connect_local_socket(&path, Instant::now() + Duration::from_secs(1)).unwrap();
        let error =
            connect_local_socket(&path, Instant::now() + Duration::from_millis(20)).unwrap_err();
        let cancelled =
            connect_local_socket_while(&path, Instant::now() + Duration::from_secs(2), |waited| {
                !waited
            })
            .unwrap_err();

        // Free the slot only when a retry follows a full queue.
        let mut accepted = None;
        let connected =
            connect_local_socket_while(&path, Instant::now() + Duration::from_secs(2), |waited| {
                if waited && accepted.is_none() {
                    accepted = Some(listener.accept().unwrap());
                }
                true
            });
        fs::remove_dir_all(root).unwrap();

        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert_eq!(cancelled.kind(), std::io::ErrorKind::Interrupted);
        assert!(accepted.is_some());
        connected.unwrap();
    }

    fn endpoints(variables: &[(&str, &str)]) -> DesktopEndpoints {
        DesktopEndpoints::from_variables(|name| {
            variables
                .iter()
                .find(|(variable, _)| *variable == name)
                .map(|(_, value)| OsString::from(value))
        })
    }

    #[test]
    fn a_display_name_resolves_inside_the_runtime_directory() {
        let live = endpoints(&[
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ("WAYLAND_DISPLAY", "wayland-1"),
            ("NIRI_SOCKET", "/run/user/1000/niri.wayland-1.sock"),
        ]);

        assert_eq!(
            live.wayland_socket(),
            Ok(Path::new("/run/user/1000/wayland-1"))
        );
        assert_eq!(
            live.niri_socket(),
            Ok(Path::new("/run/user/1000/niri.wayland-1.sock"))
        );
        assert_eq!(live.session_bus(), Ok("unix:path=/run/user/1000/bus"));
    }

    #[test]
    fn an_absolute_display_and_a_named_bus_are_taken_as_given() {
        let live = endpoints(&[
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ("WAYLAND_DISPLAY", "/tmp/desktop/wayland-7"),
            ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/tmp/desktop/bus"),
        ]);

        assert_eq!(
            live.wayland_socket(),
            Ok(Path::new("/tmp/desktop/wayland-7"))
        );
        assert_eq!(live.session_bus(), Ok("unix:path=/tmp/desktop/bus"));
    }

    #[test]
    fn a_process_outside_a_session_names_no_endpoint() {
        let headless = endpoints(&[("WAYLAND_DISPLAY", "wayland-1"), ("NIRI_SOCKET", "")]);

        assert_eq!(
            headless.wayland_socket(),
            Err(MissingEndpoint::WaylandSocket)
        );
        assert_eq!(headless.niri_socket(), Err(MissingEndpoint::NiriSocket));
        assert_eq!(headless.session_bus(), Err(MissingEndpoint::SessionBus));
        assert!(headless.connect_wayland().is_err());
    }
}
