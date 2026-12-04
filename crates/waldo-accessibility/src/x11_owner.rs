//! The process the desktop's X server records as owning an X11 window, for a
//! window Niri shows through its X11 bridge.
//!
//! Niri lists an X11 window under the bridge that shows it, never under the
//! application that drew it. The X server knows the application: it records
//! which client created each window, and the X-Resource extension reports
//! that client's process from the connection itself, not from anything the
//! client claims.

use std::{error::Error, fs, path::Path};

use waldo_endpoints::DesktopEndpoints;
use waldo_protocol::{LogicalSize, WindowState};
use x11rb::{
    connection::{Connection as _, RequestConnection as _},
    protocol::{
        res::{self, ClientIdMask, ClientIdSpec, ConnectionExt as _},
        xproto::{AtomEnum, ConnectionExt as _, MapState, Window},
    },
    rust_connection::RustConnection,
};

/// The program Niri runs to show X11 windows among its own.
const BRIDGE_EXECUTABLE: &str = "xwayland-satellite";
/// How many of the X server's top-level windows are searched for the window.
const MAX_X11_WINDOWS: usize = 512;
/// The longest window title read, in 32-bit units.
const TITLE_LENGTH: u32 = 1024;

/// Whose the window is, as far as the desktop's X server says.
#[derive(Clone)]
pub(crate) enum X11Owner {
    /// The window's process is not the desktop's X11 bridge, so the window
    /// is not an X11 window.
    NotBridged,
    /// The X server records the one X11 window that is the observed window
    /// as created by this process.
    Process(u32),
    /// The window is shown through X11, and this clause says why the
    /// process that owns it was not established.
    Unknown(String),
}

/// The process owning `window` according to the X server Niri serves X11
/// windows from, when Niri shows the window through its X11 bridge. The
/// server is asked only for such a window: connecting to it otherwise would
/// start the bridge.
pub(crate) fn x11_owner(
    endpoints: &DesktopEndpoints,
    window: &WindowState,
    size: Option<LogicalSize>,
) -> X11Owner {
    let Some(bridge) = window.pid.filter(|pid| is_bridge(Path::new("/proc"), *pid)) else {
        return X11Owner::NotBridged;
    };
    let Some(title) = window.title.as_deref() else {
        return X11Owner::Unknown("has no title to find its X11 window by".to_owned());
    };
    ask_server(endpoints, bridge, title, size).unwrap_or_else(|error| {
        X11Owner::Unknown(format!(
            "the desktop's X server could not be asked who owns it: {error}"
        ))
    })
}

/// Whether process `pid` runs the X11 bridge, judged from the executable
/// the kernel reports for it under `proc_root`.
fn is_bridge(proc_root: &Path, pid: u32) -> bool {
    fs::read_link(proc_root.join(pid.to_string()).join("exe"))
        .ok()
        .and_then(|executable| {
            let name = executable.file_name()?.to_str()?.to_owned();
            // A program replaced on disk while it runs keeps running.
            Some(name.strip_suffix(" (deleted)").unwrap_or(&name) == BRIDGE_EXECUTABLE)
        })
        .unwrap_or(false)
}

fn ask_server(
    endpoints: &DesktopEndpoints,
    bridge: u32,
    title: &str,
    size: Option<LogicalSize>,
) -> Result<X11Owner, Box<dyn Error>> {
    let display = endpoints
        .niri_x11_display()?
        .ok_or("Niri serves no X display")?;
    let (connection, screen) = RustConnection::connect(Some(&display))?;
    if connection
        .extension_information(res::X11_EXTENSION_NAME)?
        .is_none()
    {
        return Ok(X11Owner::Unknown(
            "the desktop's X server does not report which process owns a window".to_owned(),
        ));
    }
    connection.res_query_version(1, 2)?.reply()?;
    // Every client's process: the bridge must be among them for the server's
    // windows to be the ones Niri shows through it.
    if !client_processes(&connection, 0)?.contains(&bridge) {
        return Ok(X11Owner::Unknown(format!(
            "process {bridge}, which serves it, is not a client of the desktop's X server"
        )));
    }

    let root = connection.setup().roots[screen].root;
    let children = connection.query_tree(root)?.reply()?.children;
    if children.len() > MAX_X11_WINDOWS {
        return Ok(X11Owner::Unknown(format!(
            "the desktop's X server holds more than the {MAX_X11_WINDOWS} top-level windows searched"
        )));
    }
    let windows = viewable_windows(&connection, &children)?;
    let window = match identify(&windows, title, size) {
        Ok(window) => window,
        Err(reason) => return Ok(X11Owner::Unknown(reason.to_owned())),
    };
    Ok(match client_processes(&connection, window)?.first() {
        Some(pid) => X11Owner::Process(*pid),
        None => X11Owner::Unknown(
            "the desktop's X server does not know the process that created its X11 window"
                .to_owned(),
        ),
    })
}

/// The processes of the X clients `client` selects: the client owning that
/// resource, or every client for 0.
fn client_processes(connection: &RustConnection, client: u32) -> Result<Vec<u32>, Box<dyn Error>> {
    let pid_mask = u32::from(ClientIdMask::LOCAL_CLIENT_PID);
    Ok(connection
        .res_query_client_ids(&[ClientIdSpec {
            client,
            mask: ClientIdMask::LOCAL_CLIENT_PID,
        }])?
        .reply()?
        .ids
        .into_iter()
        .filter(|id| u32::from(id.spec.mask) & pid_mask != 0)
        .filter_map(|id| id.value.first().copied())
        .collect())
}

/// A top-level X11 window as the server shows it.
struct X11Window {
    id: Window,
    title: Option<String>,
    width: u16,
    height: u16,
}

/// The viewable windows among `children`, with their titles and sizes. A
/// window that went away while it was read is passed over.
fn viewable_windows(
    connection: &RustConnection,
    children: &[Window],
) -> Result<Vec<X11Window>, Box<dyn Error>> {
    let net_wm_name = connection
        .intern_atom(false, b"_NET_WM_NAME")?
        .reply()?
        .atom;
    let utf8_string = connection.intern_atom(false, b"UTF8_STRING")?.reply()?.atom;
    let attributes = children
        .iter()
        .map(|window| connection.get_window_attributes(*window))
        .collect::<Result<Vec<_>, _>>()?;
    let viewable: Vec<Window> = children
        .iter()
        .zip(attributes)
        .filter_map(|(window, cookie)| {
            (cookie.reply().ok()?.map_state == MapState::VIEWABLE).then_some(*window)
        })
        .collect();

    let mut requests = Vec::new();
    for window in viewable {
        requests.push((
            window,
            connection.get_property(false, window, net_wm_name, utf8_string, 0, TITLE_LENGTH)?,
            connection.get_property(
                false,
                window,
                AtomEnum::WM_NAME,
                AtomEnum::ANY,
                0,
                TITLE_LENGTH,
            )?,
            connection.get_geometry(window)?,
        ));
    }
    Ok(requests
        .into_iter()
        .filter_map(|(id, utf8_title, legacy_title, geometry)| {
            let utf8_title = utf8_title.reply().ok()?;
            let legacy_title = legacy_title.reply().ok()?;
            let geometry = geometry.reply().ok()?;
            let title = if utf8_title.value_len > 0 {
                Some(String::from_utf8_lossy(&utf8_title.value).into_owned())
            } else if legacy_title.value_len > 0 {
                // WM_NAME is Latin-1 unless the client says otherwise.
                Some(if legacy_title.type_ == u32::from(AtomEnum::STRING) {
                    legacy_title
                        .value
                        .iter()
                        .map(|byte| char::from(*byte))
                        .collect()
                } else {
                    String::from_utf8_lossy(&legacy_title.value).into_owned()
                })
            } else {
                None
            };
            Some(X11Window {
                id,
                title,
                width: geometry.width,
                height: geometry.height,
            })
        })
        .collect())
}

/// The one X11 window that is the observed window: the window carrying its
/// title, and where several do, the one of its size. The bridge shows each
/// viewable window of the server as a window of its own, titled as the X11
/// window is, so a title no other viewable window carries is that window.
fn identify(
    windows: &[X11Window],
    title: &str,
    size: Option<LogicalSize>,
) -> Result<Window, &'static str> {
    let titled: Vec<&X11Window> = windows
        .iter()
        .filter(|window| window.title.as_deref() == Some(title))
        .collect();
    match titled.as_slice() {
        [window] => Ok(window.id),
        [] => Err("no X11 window carries its title"),
        _ => {
            let sized: Vec<_> = titled
                .into_iter()
                .filter(|window| {
                    size.is_some_and(|size| {
                        (f64::from(window.width) - size.width).abs() <= 8.0
                            && (f64::from(window.height) - size.height).abs() <= 8.0
                    })
                })
                .collect();
            match sized.as_slice() {
                [window] => Ok(window.id),
                _ => Err(
                    "several X11 windows carry its title, and its size does not tell them apart",
                ),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{env, fs, os::unix::fs::symlink};

    use waldo_protocol::LogicalSize;

    use super::{X11Window, identify, is_bridge};

    fn window(id: u32, title: &str, width: u16, height: u16) -> X11Window {
        X11Window {
            id,
            title: Some(title.to_owned()),
            width,
            height,
        }
    }

    #[test]
    fn a_title_no_other_x11_window_carries_identifies_the_window() {
        let windows = [
            window(1, "Terminal", 300, 200),
            window(2, "xeyes", 150, 100),
        ];

        assert_eq!(identify(&windows, "xeyes", None), Ok(2));
        assert!(identify(&windows, "xclock", None).is_err());
    }

    #[test]
    fn a_shared_title_is_told_apart_only_by_size() {
        let windows = [window(1, "xeyes", 300, 200), window(2, "xeyes", 150, 100)];
        let size = |width, height| Some(LogicalSize { width, height });

        assert_eq!(identify(&windows, "xeyes", size(150.0, 100.0)), Ok(2));
        assert!(identify(&windows, "xeyes", None).is_err());
        assert!(identify(&windows, "xeyes", size(640.0, 480.0)).is_err());
        let same_size = [window(1, "xeyes", 150, 100), window(2, "xeyes", 150, 100)];
        assert!(identify(&same_size, "xeyes", size(150.0, 100.0)).is_err());
    }

    #[test]
    fn the_bridge_is_known_by_the_program_its_process_runs() {
        let root = env::temp_dir().join(format!("waldo-bridge-{}", std::process::id()));
        for (pid, program) in [
            (10, "/usr/bin/xwayland-satellite"),
            (11, "/usr/bin/xwayland-satellite (deleted)"),
            (12, "/usr/bin/foot"),
        ] {
            fs::create_dir_all(root.join(pid.to_string())).unwrap();
            symlink(program, root.join(pid.to_string()).join("exe")).unwrap();
        }

        let found = [10, 11, 12, 13].map(|pid| is_bridge(&root, pid));
        fs::remove_dir_all(&root).unwrap();

        assert_eq!(found, [true, true, false, false]);
    }
}
