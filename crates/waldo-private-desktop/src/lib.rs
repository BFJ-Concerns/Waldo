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
//! [`limitation`] names what is missing. The controller asks a
//! [`Readiness`], which keeps the slow part of that answer, and reports it
//! as the `private_desktop` capability. Tests that start real private
//! desktops are opt-in and require those prerequisites.

use std::{
    env,
    error::Error,
    fmt, io,
    os::unix::fs::PermissionsExt,
    panic::{self, AssertUnwindSafe},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, MutexGuard},
    thread,
    time::{Duration, Instant},
};

mod compositor;
mod display;
mod runtime;
mod surroundings;

use runtime::Runtime;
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
    Prerequisite {
        program: "systemd-run",
        purpose: "starting the desktop in a scope of its own",
    },
    Prerequisite {
        program: "systemctl",
        purpose: "ending the desktop's scope",
    },
    Prerequisite {
        program: "timeout",
        purpose: "bounding the wait when ending the desktop's scope",
    },
    Prerequisite {
        program: "busctl",
        purpose: "placing launched applications in the desktop's scope",
    },
];

/// The prerequisites not found on `PATH`.
pub fn missing_prerequisites() -> Vec<&'static Prerequisite> {
    PREREQUISITES
        .iter()
        .filter(|prerequisite| !program_on_path(prerequisite.program))
        .collect()
}

fn program_on_path(program: &str) -> bool {
    let path = env::var_os("PATH").unwrap_or_default();
    env::split_paths(&path).any(|directory| {
        directory
            .join(program)
            .metadata()
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    })
}

/// Why this machine cannot run a private desktop, or `None` when it can.
///
/// Every part is checked afresh, the accessibility service included, which
/// starts a session bus of its own and takes a noticeable fraction of a
/// second. A long-running process asks a [`Readiness`] instead.
pub fn limitation() -> Option<String> {
    program_limitation().or_else(|| runtime::check_accessibility_service(None).limitation)
}

/// What this machine lacks of the programs on `PATH` and the user's systemd
/// manager, both of which answer in milliseconds.
fn program_limitation() -> Option<String> {
    let missing = missing_prerequisites();
    if missing.is_empty() {
        return runtime::manager_limitation();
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

/// How old a kept answer about the accessibility service may grow before
/// an ask has it checked again.
pub const ACCESSIBILITY_RECHECK: Duration = Duration::from_secs(60);

/// Whether this machine can run a private desktop, as a long-running
/// process asks it: often, and with nothing to spare for the asking.
///
/// The programs on `PATH` and the user's systemd manager are checked afresh
/// at every ask. The accessibility service is checked by starting a session
/// bus in a scope of its own, which is too slow to repeat at every ask, so
/// its answer is kept: the first ask waits for the first check, and an ask
/// once the answer is [`ACCESSIBILITY_RECHECK`] old returns it at once while
/// it is checked again in the background, so that a machine which gains or
/// loses the service is noticed within that time. A desktop that starts
/// shows the service answering, and one whose accessibility bus does not
/// answer shows it failing; either replaces the kept answer. A check that
/// could not end what it started is never repeated, so that what it left is
/// left once and not once more at every recheck.
pub struct Readiness {
    shared: Arc<Shared>,
    check: Arc<dyn Fn() -> runtime::AccessibilityCheck + Send + Sync>,
    recheck: Duration,
}

struct Shared {
    kept: Mutex<Kept>,
    answered: Condvar,
}

#[derive(Default)]
struct Kept {
    /// The latest answer and when it was found.
    answer: Option<(Option<String>, Instant)>,
    checking: bool,
    left_behind: bool,
}

impl Default for Readiness {
    fn default() -> Self {
        Self::new()
    }
}

impl Readiness {
    pub fn new() -> Self {
        Self::with_check(ACCESSIBILITY_RECHECK, || {
            runtime::check_accessibility_service(None)
        })
    }

    fn with_check(
        recheck: Duration,
        check: impl Fn() -> runtime::AccessibilityCheck + Send + Sync + 'static,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                kept: Mutex::new(Kept::default()),
                answered: Condvar::new(),
            }),
            check: Arc::new(check),
            recheck,
        }
    }

    /// Begins the first check of the accessibility service, where the
    /// machine has what that check needs, so that the first ask finds it
    /// done or under way.
    pub fn check_in_background(&self) {
        if program_limitation().is_some() {
            return;
        }
        let mut kept = self.kept();
        if kept.answer.is_none() && !kept.checking {
            self.begin_check(&mut kept);
        }
    }

    /// Why this machine cannot run a private desktop, or `None` when it can.
    pub fn limitation(&self) -> Option<String> {
        program_limitation().or_else(|| self.accessibility_limitation())
    }

    fn accessibility_limitation(&self) -> Option<String> {
        let mut kept = self.kept();
        if kept.answer.is_none() && !kept.checking {
            self.begin_check(&mut kept);
        }
        let (answer, found) = loop {
            if let Some(answer) = &kept.answer {
                break answer.clone();
            }
            kept = self
                .shared
                .answered
                .wait(kept)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        };
        if found.elapsed() >= self.recheck && !kept.checking && !kept.left_behind {
            self.begin_check(&mut kept);
        }
        answer
    }

    /// Keeps what a desktop's start showed of the accessibility service.
    pub fn observe_start(&self, started: Result<&PrivateDesktop, &StartError>) {
        let limitation = match started {
            Ok(_) => None,
            Err(error) => match accessibility_failure(error) {
                Some(limitation) => Some(limitation),
                None => return,
            },
        };
        self.kept().answer = Some((limitation, Instant::now()));
        self.shared.answered.notify_all();
    }

    fn begin_check(&self, kept: &mut Kept) {
        kept.checking = true;
        let shared = Arc::clone(&self.shared);
        let check = Arc::clone(&self.check);
        thread::spawn(move || {
            let found = panic::catch_unwind(AssertUnwindSafe(|| check())).unwrap_or_else(|_| {
                runtime::AccessibilityCheck {
                    limitation: Some(
                        "a private desktop needs a working AT-SPI service: its check failed"
                            .to_owned(),
                    ),
                    left_behind: false,
                }
            });
            let mut kept = shared
                .kept
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            kept.answer = Some((found.limitation, Instant::now()));
            kept.left_behind |= found.left_behind;
            kept.checking = false;
            shared.answered.notify_all();
        });
    }

    fn kept(&self) -> MutexGuard<'_, Kept> {
        self.shared
            .kept
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// What a failed start shows of the accessibility service: a limitation
/// when the private session bus gave no answering accessibility bus, and
/// nothing when the start failed before reaching it.
fn accessibility_failure(error: &StartError) -> Option<String> {
    match error {
        StartError::Process { program, .. } if *program == runtime::ACCESSIBILITY_BUS => Some(
            format!("a private desktop needs a working AT-SPI service: {error}"),
        ),
        _ => None,
    }
}

/// What one private desktop is started with.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DesktopSpec {
    /// A fresh directory for this desktop alone, under an existing
    /// owner-only parent. It is created with owner-only permissions. Its sockets, generated compositor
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
    "DBUS_STARTER_ADDRESS",
    "DBUS_STARTER_BUS_TYPE",
    "SESSION_MANAGER",
    "DESKTOP_STARTUP_ID",
    "XDG_ACTIVATION_TOKEN",
];

/// The nested session uses a disposable home. Unset overrides that would
/// otherwise put applications back in the operator's existing profiles.
const USER_DIRECTORY_OVERRIDES: &[&str] = &[
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
    "CHROME_CONFIG_HOME",
    "CHROME_USER_DATA_DIR",
];

/// Every variable taken from a program that belongs to a private desktop,
/// before what the desktop sets.
fn removed_variables() -> impl Iterator<Item = &'static str> {
    [
        FOREIGN_DESKTOP_VARIABLES,
        USER_DIRECTORY_OVERRIDES,
        surroundings::FOREIGN_KEYRING_VARIABLES,
        surroundings::DRIVER_CHOICES,
    ]
    .into_iter()
    .flatten()
    .copied()
}

/// One running private desktop and every process that belongs to it.
#[derive(Debug)]
pub struct PrivateDesktop {
    runtime: Runtime,
    endpoints: DesktopEndpoints,
    x11_display: Result<String, String>,
}

impl PrivateDesktop {
    /// Starts the desktop's processes and returns once its compositor
    /// exposes its Wayland socket and configured output through IPC, and
    /// its accessibility bus answers through the private session bus.
    ///
    /// A new window opens at the full width of the output, and the output
    /// has the size the spec names at scale 1.
    pub fn start(spec: &DesktopSpec) -> Result<Self, StartError> {
        let missing = missing_prerequisites();
        if !missing.is_empty() {
            return Err(StartError::MissingPrerequisites(missing));
        }
        let (runtime, endpoints) = Runtime::start(spec)?;
        let x11_display = private_x11_display(&endpoints);
        Ok(Self {
            runtime,
            endpoints,
            x11_display,
        })
    }

    /// Whether the compositor and session bus are still running.
    pub fn is_running(&mut self) -> bool {
        self.runtime.is_running()
    }

    /// The directory the desktop was started in.
    pub fn directory(&self) -> &Path {
        self.runtime.directory()
    }

    /// Where the desktop's compositor, Niri IPC and session bus are reached.
    pub fn endpoints(&self) -> &DesktopEndpoints {
        &self.endpoints
    }

    /// The display Niri serves for X11 launches, or why it is unavailable.
    pub fn x11_display(&self) -> Result<&str, &str> {
        self.x11_display.as_deref().map_err(String::as_str)
    }

    /// The environment that places a launched program on this desktop and
    /// nowhere else: its runtime directory, Wayland display, Niri socket
    /// and session bus set, the X11 display when available, drawing held to
    /// software as the desktop's compositor needs, and every variable
    /// that would lead the program to another desktop removed.
    /// A program that finds no display it can
    /// use under this environment fails to start; it never opens on the
    /// live desktop.
    pub fn launch_environment(&self) -> LaunchEnvironment {
        launch_environment(self.directory(), &self.endpoints, self.x11_display().ok())
    }

    /// Records a process launched into this desktop, so that ending the
    /// desktop ends it too. `process` is the identifier the kernel reported
    /// for the launcher's own connection, which the launched program keeps.
    pub fn adopt_launched(&self, process: u32) -> io::Result<()> {
        self.runtime.attach(process)
    }

    /// Asks the compositor to exit while its off-screen display is still
    /// available, then stops the desktop's process scope and cleans up its
    /// files. Returns a payload-free reason when something of the desktop
    /// is left behind. A supervisor that failed behind a desktop that was
    /// then ended in full leaves nothing, so it is written to standard
    /// error and the desktop is reported as ended.
    pub fn end(self) -> Option<String> {
        let ending = self.runtime.end();
        let limitation = ending.cleanup_limitation();
        if limitation.is_none()
            && let Some(problems) = ending.problems()
        {
            eprintln!("Waldo private desktop ended in full after: {problems}");
        }
        limitation
    }
}

fn private_x11_display(endpoints: &DesktopEndpoints) -> Result<String, String> {
    if !program_on_path("xwayland-satellite") {
        return Err("private X11 needs xwayland-satellite on PATH".into());
    }
    if !program_on_path("Xwayland") {
        return Err("private X11 needs Xwayland on PATH".into());
    }
    endpoints
        .niri_x11_display()
        .map_err(|error| format!("could not discover the private Niri X11 display: {error}"))?
        .ok_or_else(|| {
            "private Niri did not open an X11 listener; it needs xwayland-satellite with on-demand activation support".into()
        })
}

fn launch_environment(
    directory: &Path,
    endpoints: &DesktopEndpoints,
    x11_display: Option<&str>,
) -> LaunchEnvironment {
    let mut environment = LaunchEnvironment {
        unset: removed_variables()
            .filter(|&name| name != "DISPLAY" || x11_display.is_none())
            .map(str::to_owned)
            .collect(),
        ..LaunchEnvironment::default()
    };
    let mut set = |name: &str, value: String| {
        environment.set.insert(name.to_owned(), value);
    };
    set("XDG_RUNTIME_DIR", directory.to_string_lossy().into_owned());
    set(
        "HOME",
        directory.join("home").to_string_lossy().into_owned(),
    );
    for (name, value) in surroundings::drawing() {
        set(name, value);
    }
    if let Some(display) = x11_display {
        set("DISPLAY", display.to_owned());
    }
    // Absent endpoints are named in `unset`, so the launching shell's
    // own value never stands in for one this desktop lacks.
    match endpoints.wayland_socket() {
        Ok(socket) => set("WAYLAND_DISPLAY", socket.to_string_lossy().into_owned()),
        Err(_) => environment.unset.push("WAYLAND_DISPLAY".to_owned()),
    }
    match endpoints.niri_socket() {
        Ok(socket) => set("NIRI_SOCKET", socket.to_string_lossy().into_owned()),
        Err(_) => environment.unset.push("NIRI_SOCKET".to_owned()),
    }
    match endpoints.session_bus() {
        Ok(address) => set("DBUS_SESSION_BUS_ADDRESS", address.to_owned()),
        Err(_) => environment
            .unset
            .push("DBUS_SESSION_BUS_ADDRESS".to_owned()),
    }
    environment
}

#[cfg(test)]
mod tests {
    use std::{
        path::Path,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
            mpsc,
        },
        thread,
        time::{Duration, Instant},
    };

    use waldo_endpoints::DesktopEndpoints;

    use super::{
        DesktopSpec, Readiness, StartError, launch_environment, runtime::AccessibilityCheck,
    };

    #[test]
    fn a_launched_program_is_given_this_desktop_and_no_route_to_another() {
        let directory = Path::new("/run/user/1000/waldo/desktops/2");
        let endpoints = DesktopEndpoints::new(
            directory.join("wayland-1"),
            directory.join("niri.sock"),
            "unix:path=/run/user/1000/waldo/desktops/2/bus".into(),
        );
        let environment = launch_environment(directory, &endpoints, None);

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
        assert_eq!(
            environment.set["HOME"],
            "/run/user/1000/waldo/desktops/2/home"
        );
        for foreign in [
            "WAYLAND_SOCKET",
            "DISPLAY",
            "XAUTHORITY",
            "AT_SPI_BUS_ADDRESS",
            "GNOME_KEYRING_CONTROL",
            "GBM_BACKEND",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_CACHE_HOME",
            "XDG_STATE_HOME",
            "CHROME_CONFIG_HOME",
        ] {
            assert!(environment.unset.iter().any(|name| name == foreign));
            assert!(!environment.set.contains_key(foreign));
        }
        for name in environment.set.keys() {
            assert!(!environment.unset.contains(name), "{name}");
        }
    }

    fn counted_check(
        count: &Arc<AtomicUsize>,
        limitation: Option<&'static str>,
        left_behind: bool,
    ) -> impl Fn() -> AccessibilityCheck + Send + Sync + 'static {
        let count = Arc::clone(count);
        move || {
            count.fetch_add(1, Ordering::SeqCst);
            AccessibilityCheck {
                limitation: limitation.map(str::to_owned),
                left_behind,
            }
        }
    }

    fn wait_until(mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !condition() {
            assert!(Instant::now() < deadline, "timed out");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn the_accessibility_answer_is_checked_once_and_then_kept() {
        let count = Arc::new(AtomicUsize::new(0));
        let readiness = Readiness::with_check(
            Duration::from_secs(3600),
            counted_check(&count, Some("no registry"), false),
        );
        for _ in 0..5 {
            assert_eq!(
                readiness.accessibility_limitation().as_deref(),
                Some("no registry")
            );
        }
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn an_old_answer_is_returned_at_once_and_rechecked_behind_it() {
        let count = Arc::new(AtomicUsize::new(0));
        let (release, released) = mpsc::channel::<()>();
        let released = Mutex::new(released);
        let gained = Arc::new(AtomicBool::new(false));
        let check = {
            let count = Arc::clone(&count);
            let gained = Arc::clone(&gained);
            move || {
                // Every check after the first waits to be let through.
                if count.fetch_add(1, Ordering::SeqCst) > 0 {
                    released.lock().unwrap().recv().unwrap();
                }
                AccessibilityCheck {
                    limitation: (!gained.load(Ordering::SeqCst)).then(|| "no registry".to_owned()),
                    left_behind: false,
                }
            }
        };
        let readiness = Readiness::with_check(Duration::ZERO, check);
        assert!(readiness.accessibility_limitation().is_some());

        // The machine gains the service. The next ask returns the old
        // answer without waiting, while the recheck it began is held.
        gained.store(true, Ordering::SeqCst);
        assert!(readiness.accessibility_limitation().is_some());
        wait_until(|| count.load(Ordering::SeqCst) == 2);
        // Asks while that recheck is under way begin no other.
        assert!(readiness.accessibility_limitation().is_some());
        assert_eq!(count.load(Ordering::SeqCst), 2);

        release.send(()).unwrap();
        wait_until(|| !readiness.kept().checking);
        drop(release);
        assert!(readiness.kept().answer.as_ref().unwrap().0.is_none());
    }

    #[test]
    fn a_check_that_left_something_behind_is_not_repeated() {
        let count = Arc::new(AtomicUsize::new(0));
        let readiness = Readiness::with_check(
            Duration::ZERO,
            counted_check(&count, Some("could not end"), true),
        );
        for _ in 0..5 {
            assert_eq!(
                readiness.accessibility_limitation().as_deref(),
                Some("could not end")
            );
        }
        thread::sleep(Duration::from_millis(50));
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_start_replaces_the_kept_answer_only_where_it_reached_the_service() {
        let count = Arc::new(AtomicUsize::new(0));
        let readiness = Readiness::with_check(
            Duration::from_secs(3600),
            counted_check(&count, None, false),
        );
        assert_eq!(readiness.accessibility_limitation(), None);

        readiness.observe_start(Err(&StartError::Process {
            program: "niri",
            detail: "timed out".to_owned(),
        }));
        assert_eq!(readiness.accessibility_limitation(), None);

        readiness.observe_start(Err(&StartError::Process {
            program: crate::runtime::ACCESSIBILITY_BUS,
            detail: "org.a11y.Bus was not provided".to_owned(),
        }));
        let limitation = readiness.accessibility_limitation().unwrap();
        assert!(limitation.contains("AT-SPI"), "{limitation}");
        assert!(limitation.contains("org.a11y.Bus"), "{limitation}");
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_check_that_panics_still_answers() {
        let readiness = Readiness::with_check(Duration::from_secs(3600), || panic!("check"));
        let limitation = readiness.accessibility_limitation().unwrap();
        assert!(limitation.contains("AT-SPI"), "{limitation}");
    }

    #[test]
    fn x11_launch_uses_the_private_display_without_inheriting_authority() {
        let environment = launch_environment(
            Path::new("/run/user/1000/waldo/desktops/2"),
            &DesktopEndpoints::new(
                "/private/wayland-1".into(),
                "/private/niri.sock".into(),
                "unix:path=/private/bus".into(),
            ),
            Some(":4"),
        );

        assert_eq!(environment.set["DISPLAY"], ":4");
        assert!(!environment.unset.iter().any(|name| name == "DISPLAY"));
        assert!(!environment.set.contains_key("XAUTHORITY"));
        assert!(environment.unset.iter().any(|name| name == "XAUTHORITY"));
    }

    #[test]
    fn the_default_output_fits_ordinary_desktop_applications() {
        let spec = DesktopSpec::in_directory("/run/user/1000/waldo/desktops/2");
        assert_eq!((spec.output_width, spec.output_height), (1920, 1080));
    }
}
