//! The process the desktop's X server records as owning an X11 window, for a
//! window Niri shows through its X11 bridge.
//!
//! Niri lists an X11 window under the bridge that shows it, never under the
//! application that drew it. The X server knows the application: it records
//! which client created each window, and the X-Resource extension reports
//! that client's process from the connection itself, not from anything the
//! client claims.

use std::{error::Error, fs, path::Path, time::Duration};

use waldo_endpoints::DesktopEndpoints;
use waldo_protocol::{LogicalSize, WindowState};
use x11rb::{
    connection::{Connection as _, RequestConnection as _},
    errors::ReplyError,
    protocol::{
        res::{self, ClientIdMask, ClientIdSpec, ConnectionExt as _},
        xproto::{AtomEnum, ConnectionExt as _, MapState, Window},
    },
    rust_connection::{RustConnection, Stream},
};

mod deadline;

const X11_OWNER_TIMEOUT: Duration = Duration::from_secs(2);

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
    let Some(bridge) = window.pid.filter(|pid| is_x11_bridge(*pid)) else {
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

/// Whether process `pid` is the bridge that shows X11 windows among Niri's.
/// Niri lists each of them under it, whichever application drew the window,
/// and it reads the clipboard for them all.
pub fn is_x11_bridge(pid: u32) -> bool {
    is_bridge(Path::new("/proc"), pid)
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
    let (connection, screen) = deadline::connect(&display, X11_OWNER_TIMEOUT)?;
    owner_on_server(&connection, screen, bridge, title, size, |_| {})
}

/// The process owning the one X11 window on `connection`'s server that is
/// the window titled `title`, which the bridge process `bridge` shows.
fn owner_on_server(
    connection: &RustConnection<impl Stream>,
    screen: usize,
    bridge: u32,
    title: &str,
    size: Option<LogicalSize>,
    after_attributes: impl FnOnce(&[Window]),
) -> Result<X11Owner, Box<dyn Error>> {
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
    if !client_processes(connection, 0)?.contains(&bridge) {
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
    let Some(windows) = viewable_windows(connection, &children, after_attributes)? else {
        return Ok(X11Owner::Unknown(
            "an X11 window of the desktop's X server could not be read, and it may be the one that is the observed window"
                .to_owned(),
        ));
    };
    let window = match identify(&windows, title, size) {
        Ok(window) => window,
        Err(reason) => return Ok(X11Owner::Unknown(reason.to_owned())),
    };
    Ok(match client_processes(connection, window)?.first() {
        Some(pid) => X11Owner::Process(*pid),
        None => X11Owner::Unknown(
            "the desktop's X server does not know the process that created its X11 window"
                .to_owned(),
        ),
    })
}

/// The processes of the X clients `client` selects: the client owning that
/// resource, or every client for 0.
fn client_processes(
    connection: &RustConnection<impl Stream>,
    client: u32,
) -> Result<Vec<u32>, Box<dyn Error>> {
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

/// The viewable windows among `children`, with their titles and sizes;
/// `None` when any window could not be read. A window whose attributes,
/// title or size failed to read, or that went away while it was read, may
/// have been the observed window, so the rest show no window to be the
/// only one carrying its title.
fn viewable_windows(
    connection: &RustConnection<impl Stream>,
    children: &[Window],
    after_attributes: impl FnOnce(&[Window]),
) -> Result<Option<Vec<X11Window>>, Box<dyn Error>> {
    let net_wm_name = connection
        .intern_atom(false, b"_NET_WM_NAME")?
        .reply()?
        .atom;
    let utf8_string = connection.intern_atom(false, b"UTF8_STRING")?.reply()?.atom;
    let attributes = children
        .iter()
        .map(|window| connection.get_window_attributes(*window))
        .collect::<Result<Vec<_>, _>>()?;
    let mut viewable = Vec::new();
    for (window, cookie) in children.iter().zip(attributes) {
        let Some(attributes) = answered(cookie.reply())? else {
            return Ok(None);
        };
        if attributes.map_state == MapState::VIEWABLE {
            viewable.push(*window);
        }
    }

    after_attributes(&viewable);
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
    let mut windows = Vec::new();
    for (id, utf8_title, legacy_title, geometry) in requests {
        let (Some(utf8_title), Some(legacy_title), Some(geometry)) = (
            answered(utf8_title.reply())?,
            answered(legacy_title.reply())?,
            answered(geometry.reply())?,
        ) else {
            return Ok(None);
        };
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
        windows.push(X11Window {
            id,
            title,
            width: geometry.width,
            height: geometry.height,
        });
    }
    Ok(Some(windows))
}

/// A reply the server answered; `None` where it refused the request, as it
/// does for a window that has gone. A lost connection stays an error.
fn answered<T>(reply: Result<T, ReplyError>) -> Result<Option<T>, Box<dyn Error>> {
    match reply {
        Ok(reply) => Ok(Some(reply)),
        Err(ReplyError::X11Error(_)) => Ok(None),
        Err(error) => Err(error.into()),
    }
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
    use std::{
        env, fs,
        io::{BufRead as _, BufReader, Write as _},
        os::{fd::AsFd as _, unix::fs::symlink},
        process::{Child, Command, Stdio},
        time::{Duration, Instant},
    };

    use nix::{
        errno::Errno,
        poll::{PollFd, PollFlags, PollTimeout, poll},
    };
    use waldo_protocol::LogicalSize;
    use x11rb::{
        connection::Connection as _,
        protocol::xproto::{AtomEnum, ConnectionExt as _, CreateWindowAux, PropMode, WindowClass},
        rust_connection::RustConnection,
        wrapper::ConnectionExt as _,
    };

    use super::{X11Owner, X11Window, identify, is_bridge, owner_on_server};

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

    /// Set in a copy of the test binary that holds an X11 window open for
    /// the X server test: `<display> <title> <width> <height>`. It is
    /// internal to the test, not a Waldo setting, so it carries no `WALDO_`
    /// prefix.
    const WINDOW_HOLDER: &str = "X11_OWNER_TEST_WINDOW";
    const TEST_AUTHORITY: &str = "X11_OWNER_TEST_AUTHORITY";
    const X_SERVER_TEST: &str =
        "x11_owner::tests::the_x_server_names_the_process_that_created_the_window";

    #[test]
    #[ignore = "requires Xvfb"]
    fn the_x_server_names_the_process_that_created_the_window() {
        if let Ok(spec) = env::var(WINDOW_HOLDER) {
            hold_window(&spec);
            return;
        }
        let Some(authority) = env::var_os(TEST_AUTHORITY) else {
            // Xauthority is process-wide. Keep the fixture cookie in a child
            // process so parallel tests retain their usual X11 environment.
            let directory =
                nix::unistd::mkdtemp(&env::temp_dir().join("waldo-xauth-XXXXXX")).unwrap();
            let authority = directory.join("authority");
            let mut record = u16::MAX.to_be_bytes().to_vec();
            for field in [
                b"".as_slice(),
                b"",
                b"MIT-MAGIC-COOKIE-1",
                b"waldo-x11-cookie",
            ] {
                record.extend_from_slice(&(field.len() as u16).to_be_bytes());
                record.extend_from_slice(field);
            }
            std::fs::write(&authority, record).unwrap();
            let status = Command::new(env::current_exe().unwrap())
                .args([X_SERVER_TEST, "--exact", "--ignored", "--nocapture"])
                .env(TEST_AUTHORITY, &authority)
                .env("XAUTHORITY", &authority)
                .status();
            std::fs::remove_dir_all(directory).unwrap();
            assert!(status.unwrap().success());
            return;
        };
        let server = XServer::start(&authority);
        let connect =
            || super::deadline::connect(&server.display, super::X11_OWNER_TIMEOUT).unwrap();
        // A connection without the cookie is refused by the server itself,
        // within the same deadline as any other exchange.
        let display = server.display.strip_prefix(':').unwrap();
        let raw =
            std::os::unix::net::UnixStream::connect(format!("/tmp/.X11-unix/X{display}")).unwrap();
        let (stream, _) = x11rb::rust_connection::DefaultStream::from_unix_stream(raw).unwrap();
        let stream = waldo_endpoints::X11DeadlineStream::new(
            stream,
            std::time::Instant::now() + super::X11_OWNER_TIMEOUT,
        );
        let refused = RustConnection::connect_to_stream(stream, 0).err();
        assert!(
            matches!(
                refused,
                Some(
                    x11rb::errors::ConnectError::SetupFailed(_)
                        | x11rb::errors::ConnectError::SetupAuthenticate(_)
                )
            ),
            "{refused:?}"
        );

        let bridge = std::process::id();
        let size = |width, height| Some(LogicalSize { width, height });
        let owner = |title: &str, size| {
            let (connection, screen) = connect();
            match owner_on_server(&connection, screen, bridge, title, size, |_| {}).unwrap() {
                X11Owner::Process(pid) => Ok(pid),
                X11Owner::Unknown(reason) => Err(reason),
                X11Owner::NotBridged => unreachable!("the server is asked directly"),
            }
        };

        let intended = server.window("Editor", 300, 200);
        let decoy = server.window("Editor", 640, 480);
        let notes = server.window("Notes", 640, 480);
        assert_eq!(owner("Notes", None), Ok(notes.pid()));
        assert_eq!(owner("Editor", size(300.0, 200.0)), Ok(intended.pid()));
        assert_eq!(owner("Editor", size(640.0, 480.0)), Ok(decoy.pid()));
        assert!(owner("Editor", None).is_err());
        assert!(owner("Missing", size(300.0, 200.0)).is_err());

        let twin = server.window("Editor", 300, 200);
        assert!(owner("Editor", size(300.0, 200.0)).is_err());
        let (connection, _) = connect();
        // Wait for the server to remove the twin before listing the windows.
        // Reaping its process alone does not synchronise with the X server.
        connection
            .destroy_window(twin.window)
            .unwrap()
            .check()
            .unwrap();
        drop(twin);

        let (connection, screen) = connect();
        let root = connection.setup().roots[screen].root;
        let mut children = connection
            .query_tree(root)
            .unwrap()
            .reply()
            .unwrap()
            .children;
        assert!(
            super::viewable_windows(&connection, &children, |_| {})
                .unwrap()
                .is_some()
        );
        children.push(connection.generate_id().unwrap());
        assert!(
            super::viewable_windows(&connection, &children, |_| {
                panic!("unreadable attributes must stop the search before titles and sizes");
            })
            .unwrap()
            .is_none()
        );

        // The race happens after the server confirmed the decoy was
        // viewable. Notes would otherwise be an unambiguous match.
        let (connection, screen) = connect();
        let mut removed_during_read = false;
        let result = owner_on_server(&connection, screen, bridge, "Notes", None, |viewable| {
            assert!(viewable.contains(&decoy.window));
            connection
                .destroy_window(decoy.window)
                .unwrap()
                .check()
                .unwrap();
            removed_during_read = true;
        })
        .unwrap();
        assert!(removed_during_read);
        let X11Owner::Unknown(reason) = result else {
            panic!("a window lost after its attributes were read must prevent identification");
        };
        assert!(reason.contains("an X11 window of the desktop's X server could not be read"));
        assert_eq!(owner("Notes", None), Ok(notes.pid()));

        // A healthy server can complete setup and still be out of time for
        // the search. A fresh deadline at the first query would find Notes.
        let short_budget = std::time::Duration::from_secs(2);
        let (expired, screen) = super::deadline::connect(&server.display, short_budget).unwrap();
        std::thread::sleep(short_budget);
        assert!(owner_on_server(&expired, screen, bridge, "Notes", None, |_| {}).is_err());

        let (connection, screen) = connect();
        assert!(
            Command::new("kill")
                .args(["-STOP", &server.process.id().to_string()])
                .status()
                .unwrap()
                .success()
        );
        let error = match owner_on_server(&connection, screen, bridge, "Notes", None, |_| {}) {
            Err(error) => error,
            Ok(_) => panic!("an unresponsive X server should time out"),
        };
        assert!(
            error.to_string().contains("X11 reply deadline elapsed"),
            "{error}"
        );
    }

    /// A private X server, ended when dropped.
    struct XServer {
        process: Child,
        display: String,
    }

    impl XServer {
        fn start(authority: &std::ffi::OsStr) -> Self {
            let mut process = Command::new("sh")
                .args([
                    "-c",
                    r#"exec Xvfb -displayfd 3 -nolisten tcp -screen 0 1280x1024x24 -auth "$1" 3>&1 1>&2"#,
                    "_",
                ])
                .arg(authority)
                .stdout(Stdio::piped())
                .spawn()
                .expect("Xvfb must be installed to run this test");
            let mut stdout = BufReader::new(process.stdout.take().unwrap());
            let mut server = Self {
                process,
                display: String::new(),
            };
            let number = wait_for_readiness("Xvfb display allocation", &mut stdout, |line| {
                line.parse::<u16>().ok()
            });
            server.display = format!(":{number}");
            server
        }

        /// A window held open by a process of its own until the returned
        /// holder is dropped.
        fn window(&self, title: &str, width: u16, height: u16) -> WindowHolder {
            let mut process = Command::new(env::current_exe().unwrap())
                .args([X_SERVER_TEST, "--exact", "--ignored", "--nocapture"])
                .env(
                    WINDOW_HOLDER,
                    format!("{} {title} {width} {height}", self.display),
                )
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut stdout = BufReader::new(process.stdout.take().unwrap());
            let mut holder = WindowHolder { process, window: 0 };
            let fixture = format!("X11 window holder {title:?} ({width}x{height})");
            holder.window = wait_for_readiness(&fixture, &mut stdout, |line| {
                line.strip_prefix("ready ")?.parse().ok()
            });
            holder
        }
    }

    /// Reads fixture readiness through an absolute deadline, including when
    /// the test harness prefixes output or a child writes a partial line.
    fn wait_for_readiness<T>(
        fixture: &str,
        stdout: &mut BufReader<std::process::ChildStdout>,
        parse: impl Fn(&str) -> Option<T>,
    ) -> T {
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut output = Vec::new();
        let mut line_start = 0;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "{fixture} readiness timed out. Readiness output: {:?}",
                String::from_utf8_lossy(&output)
            );
            if stdout.buffer().is_empty() {
                let mut fds = [PollFd::new(stdout.get_ref().as_fd(), PollFlags::POLLIN)];
                match poll(&mut fds, PollTimeout::try_from(remaining).unwrap()) {
                    Ok(0) | Err(Errno::EINTR) => continue,
                    Ok(_) => {}
                    Err(error) => panic!("cannot wait for {fixture} readiness: {error}"),
                }
            }
            let bytes = stdout.fill_buf().unwrap();
            assert!(
                !bytes.is_empty(),
                "{fixture} closed its readiness pipe. Readiness output: {:?}",
                String::from_utf8_lossy(&output)
            );
            if let Some(newline) = bytes.iter().position(|byte| *byte == b'\n') {
                output.extend_from_slice(&bytes[..=newline]);
                stdout.consume(newline + 1);
                let line_end = output.len() - 1;
                if let Some(ready) = parse(&String::from_utf8_lossy(&output[line_start..line_end]))
                {
                    return ready;
                }
                line_start = output.len();
            } else {
                let read = bytes.len();
                output.extend_from_slice(bytes);
                stdout.consume(read);
            }
        }
    }

    impl Drop for XServer {
        fn drop(&mut self) {
            let _ = self.process.kill();
            let _ = self.process.wait();
        }
    }

    struct WindowHolder {
        process: Child,
        window: u32,
    }

    impl WindowHolder {
        fn pid(&self) -> u32 {
            self.process.id()
        }
    }

    impl Drop for WindowHolder {
        fn drop(&mut self) {
            let _ = self.process.kill();
            let _ = self.process.wait();
        }
    }

    /// Opens the window `spec` describes and reports `ready <id>`. The
    /// child keeps the window open while its standard input stays open.
    /// The parent kills and reaps the child when it drops the holder.
    fn hold_window(spec: &str) {
        let parts: Vec<&str> = spec.split(' ').collect();
        let [display, title, width, height] = parts.as_slice() else {
            panic!("{WINDOW_HOLDER} must be `<display> <title> <width> <height>`");
        };
        let (connection, screen) = RustConnection::connect(Some(display)).unwrap();
        let root = connection.setup().roots[screen].root;
        let window = connection.generate_id().unwrap();
        connection
            .create_window(
                0,
                window,
                root,
                0,
                0,
                width.parse().unwrap(),
                height.parse().unwrap(),
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
        connection
            .change_property8(
                PropMode::REPLACE,
                window,
                AtomEnum::WM_NAME,
                AtomEnum::STRING,
                title.as_bytes(),
            )
            .unwrap();
        connection.map_window(window).unwrap();
        connection.sync().unwrap();
        // The harness can begin a line with the test name.
        println!("\nready {window}");
        std::io::stdout().flush().unwrap();
        let mut rest = String::new();
        while std::io::stdin().read_line(&mut rest).unwrap() > 0 {}
    }
}
