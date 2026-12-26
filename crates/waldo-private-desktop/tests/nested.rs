use std::{
    collections::BTreeSet,
    env, fs,
    io::Write,
    os::unix::{fs::DirBuilderExt, process::CommandExt},
    path::Path,
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};

use nix::{
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use waldo_niri::{NiriInspector, NiriSnapshot};
use waldo_private_desktop::{DesktopSpec, PrivateDesktop};
use zbus::{
    blocking::{Connection, Proxy, connection::Builder as BusBuilder},
    zvariant::OwnedObjectPath,
};

static NEXT: AtomicU64 = AtomicU64::new(1);

#[test]
#[ignore = "requires Niri, Xvfb, AT-SPI, GTK 4 PyGObject and a systemd user manager"]
fn independent_desktops_have_a_seat_output_and_buses_and_end_their_applications() {
    let root = test_directory();
    let first = PrivateDesktop::start(&DesktopSpec::in_directory(root.0.join("one"))).unwrap();
    let second = PrivateDesktop::start(&DesktopSpec::in_directory(root.0.join("two"))).unwrap();
    let third = PrivateDesktop::start(&DesktopSpec::in_directory(root.0.join("three"))).unwrap();

    let mut buses = BTreeSet::new();
    let mut accessibility_buses = BTreeSet::new();
    for desktop in [&first, &second, &third] {
        let snapshot = inspect(desktop);
        assert_eq!(snapshot.outputs.len(), 1);
        let output = &snapshot.outputs[0];
        assert_eq!(
            (
                output.logical_bounds.width,
                output.logical_bounds.height,
                output.scale
            ),
            (1920.0, 1080.0, 1.0)
        );
        assert!(snapshot.windows.is_empty());
        assert!(
            snapshot
                .profile
                .protocols
                .iter()
                .any(|protocol| protocol.interface == "wl_seat")
        );
        assert!(buses.insert(desktop.endpoints().session_bus().unwrap()));
        let address = accessibility_address(desktop);
        assert!(accessibility_buses.insert(address.clone()));
        assert!(accessible_applications(&bus(&address)).is_empty());
        assert!(accessibility_switch(desktop));
    }

    let mut gtk = launch_gtk(&first);
    let inspector = NiriInspector::new(first.endpoints().clone());
    wait_until("GTK window to appear", || {
        try_inspect(&inspector).is_some_and(|snapshot| {
            snapshot
                .windows
                .iter()
                .any(|window| window.title.as_deref() == Some("Waldo private desktop fixture"))
        })
    });
    let accessibility = bus(&accessibility_address(&first));
    wait_until("GTK application to register with AT-SPI", || {
        !accessible_applications(&accessibility).is_empty()
    });
    assert!(inspect(&second).windows.is_empty());

    let (mut application, descendant) = launch_application(&first);
    let (mut outside, outside_descendant) = launch_application(&second);
    let first_directory = first.directory().to_owned();
    let first_wayland = first.endpoints().wayland_socket().unwrap().to_owned();
    assert_eq!(first.end(), None);
    assert!(!first_directory.exists());
    assert!(std::os::unix::net::UnixStream::connect(first_wayland).is_err());
    assert!(!application.wait().unwrap().success());
    wait_until("first desktop descendant to exit", || {
        process_has_ended(descendant)
    });
    assert!(outside.try_wait().unwrap().is_none());
    assert!(!gtk.wait().unwrap().success());
    assert!(second.endpoints().connect_wayland().is_ok());
    assert!(third.endpoints().connect_wayland().is_ok());
    assert_eq!(second.end(), None);
    assert!(!outside.wait().unwrap().success());
    wait_until("second desktop descendant to exit", || {
        process_has_ended(outside_descendant)
    });
    assert_eq!(third.end(), None);
}

#[test]
#[ignore = "requires Niri, Xvfb, AT-SPI and a systemd user manager"]
fn failed_start_removes_its_runtime_directory() {
    let root = test_directory();
    let directory = root.0.join("failed");
    let mut spec = DesktopSpec::in_directory(&directory);
    spec.output_width = u32::MAX;
    let healthy = PrivateDesktop::start(&DesktopSpec::in_directory(root.0.join("ok"))).unwrap();
    assert_eq!(healthy.end(), None);
    assert!(matches!(
        PrivateDesktop::start(&spec),
        Err(waldo_private_desktop::StartError::Process {
            program: "Xvfb",
            ..
        })
    ));
    assert!(!directory.exists());
}

/// As `timeout` and Ctrl+C end a program: with the processes it started.
#[test]
#[ignore = "requires Niri, Xvfb, AT-SPI and a systemd user manager"]
fn a_program_ended_with_its_process_group_leaves_nothing_of_its_desktop() {
    const DIRECTORY: &str = "WALDO_TEST_DESKTOP_TO_ABANDON";
    if let Some(directory) = env::var_os(DIRECTORY) {
        let desktop = PrivateDesktop::start(&DesktopSpec::in_directory(&directory)).unwrap();
        let (_application, pid) = launch_application(&desktop);
        let started = Path::new(&directory).with_extension("started");
        fs::write(started, pid.to_string()).unwrap();
        thread::sleep(Duration::from_secs(60));
        panic!("nobody ended this program");
    }

    let root = test_directory();
    let directory = root.0.join("desktop");
    // This test again, as the program that is ended.
    let mut program = Command::new(env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "a_program_ended_with_its_process_group_leaves_nothing_of_its_desktop",
        ])
        .env(DIRECTORY, &directory)
        .process_group(0)
        .spawn()
        .unwrap();
    let mut application = None;
    wait_until("the program to have its desktop", || {
        assert_eq!(program.try_wait().unwrap(), None, "the program ended");
        application = fs::read_to_string(directory.with_extension("started"))
            .ok()
            .and_then(|pid| pid.parse().ok());
        application.is_some()
    });
    killpg(
        Pid::from_raw(program.id().try_into().unwrap()),
        Signal::SIGTERM,
    )
    .unwrap();
    program.wait().unwrap();
    wait_until("the desktop to go", || !directory.exists());
    assert!(process_has_ended(application.unwrap()));
}

/// Where the machine has a card whose buffers the compositor cannot map, as
/// NVIDIA's, a program that draws with it dies as it shows its first frame.
/// Without such a card, only what opens over the page can fail this test.
#[test]
#[ignore = "requires Niri, Xvfb, AT-SPI, a Chromium browser and a systemd user manager"]
fn browsers_show_their_page_by_their_plain_command_with_nothing_over_it() {
    let root = test_directory();
    let programs = chromium_programs();
    // Each on a desktop of its own, so that each meets a new home.
    let shown = thread::scope(|scope| {
        let shows: Vec<_> = programs
            .iter()
            .map(|program| {
                let directory = root.0.join(program);
                scope.spawn(move || shows_its_page_alone(program, &directory))
            })
            .collect();
        shows
            .into_iter()
            .map(|show| show.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert!(shown.contains(&true), "no Chromium browser that runs here");
}

/// Whether the machine lets the browser run, having seen it show its page
/// alone if so. Ubuntu refuses its sandbox to a browser installed without an
/// AppArmor profile, which then ends at once on any desktop, saying so.
fn shows_its_page_alone(program: &str, directory: &Path) -> bool {
    const TITLE: &str = "Waldo plain page";
    let desktop = PrivateDesktop::start(&DesktopSpec::in_directory(directory)).unwrap();
    let home = desktop.directory().join("home");
    let page = home.join("page.html");
    fs::write(&page, format!("<title>{TITLE}</title><h1>{TITLE}</h1>")).unwrap();
    // Chrome's terms are the operator's to accept, and this machine's may
    // not have.
    let chrome = home.join(".config/google-chrome");
    fs::create_dir_all(&chrome).unwrap();
    fs::write(chrome.join("First Run"), "").unwrap();

    let mut command = desktop_command(&desktop, "sh");
    command.args(["-c", "read -r ready && exec \"$@\"", "_", program]);
    if program.starts_with("electron") {
        let application = home.join("application");
        fs::create_dir(&application).unwrap();
        fs::write(application.join("package.json"), r#"{"main": "main.js"}"#).unwrap();
        fs::write(
            application.join("main.js"),
            "const { app, BrowserWindow } = require('electron');
             app.whenReady().then(() => new BrowserWindow().loadFile('../page.html'));",
        )
        .unwrap();
        command.arg(application);
    } else {
        command.arg(&page);
    }
    let said = home.join("said");
    command.stderr(fs::File::create(&said).unwrap());
    let mut browser = launch_scoped(&desktop, command);
    let said = || String::from_utf8_lossy(&fs::read(&said).unwrap()).into_owned();

    let inspector = NiriInspector::new(desktop.endpoints().clone());
    let titles = || {
        try_inspect(&inspector).map(|snapshot| {
            snapshot
                .windows
                .into_iter()
                .map(|window| window.title.unwrap_or_default())
                .collect::<Vec<_>>()
        })
    };
    let mut refused = false;
    wait_until(&format!("{program} to show its page"), || {
        if let Some(status) = browser.try_wait().unwrap() {
            let said = said();
            refused = said.contains("No usable sandbox!");
            assert!(refused, "{program} ended with {status}: {said}");
            return true;
        }
        titles().is_some_and(|titles| titles.iter().any(|title| title.starts_with(TITLE)))
    });
    if refused {
        leave_out(program, "this machine refuses it a sandbox");
        assert_eq!(desktop.end(), None);
        return false;
    }
    // A prompt comes with the page or shortly after it.
    let watched = Instant::now() + Duration::from_secs(4);
    while Instant::now() < watched {
        assert_eq!(
            browser.try_wait().unwrap(),
            None,
            "{program} ended: {}",
            said()
        );
        if let Some(titles) = titles() {
            assert!(
                titles.len() == 1 && titles[0].starts_with(TITLE),
                "{program}: {titles:?}"
            );
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(desktop.end(), None);
    browser.wait().unwrap();
    true
}

/// Say that a program was not tried, and why. `scripts/gate` names a file for
/// this, and gives what is in it in its summary.
fn leave_out(program: &str, reason: &str) {
    // Written past the capture of a passing test's output.
    let _ = writeln!(std::io::stderr(), "{program} left out: {reason}");
    if let Some(summary) = env::var_os("WALDO_TEST_LEFT_OUT") {
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(summary)
            .unwrap()
            // In one write, since each program is tried on a thread of its own.
            .write_all(format!("{program}\t{reason}\n").as_bytes())
            .unwrap();
    }
}

/// Every Chromium browser and Electron on `PATH`, one of each. Electron may
/// be installed under a name with its version.
fn chromium_programs() -> Vec<String> {
    let installed: BTreeSet<String> = env::split_paths(&env::var_os("PATH").unwrap())
        .filter_map(|directory| fs::read_dir(directory).ok())
        .flatten()
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .collect();
    let mut programs: Vec<String> = [
        ["google-chrome-stable", "google-chrome"].as_slice(),
        &["chromium", "chromium-browser"],
        &["brave", "brave-browser"],
    ]
    .iter()
    .filter_map(|names| names.iter().find(|name| installed.contains(**name)))
    .map(|name| (*name).to_owned())
    .collect();
    programs.extend(
        installed
            .iter()
            .rfind(|name| {
                name.strip_prefix("electron")
                    .is_some_and(|version| version.chars().all(|digit| digit.is_ascii_digit()))
            })
            .cloned(),
    );
    programs
}

#[test]
#[ignore = "requires Niri, Xvfb, AT-SPI, GNOME Keyring and a systemd user manager"]
fn a_program_can_keep_a_password_without_anybody_being_asked() {
    let root = test_directory();
    let desktop =
        PrivateDesktop::start(&DesktopSpec::in_directory(root.0.join("desktop"))).unwrap();
    let session = bus(desktop.endpoints().session_bus().unwrap());
    let secrets = Proxy::new(
        &session,
        "org.freedesktop.secrets",
        "/org/freedesktop/secrets",
        "org.freedesktop.Secret.Service",
    )
    .unwrap();
    let keyring: OwnedObjectPath = secrets.call("ReadAlias", &("default",)).unwrap();
    assert_ne!(keyring.as_str(), "/", "there is no keyring to keep it in");
    let locked: bool = Proxy::new(
        &session,
        "org.freedesktop.secrets",
        keyring,
        "org.freedesktop.Secret.Collection",
    )
    .unwrap()
    .get_property("Locked")
    .unwrap();
    assert!(!locked);
    assert!(
        desktop
            .directory()
            .join("home/.local/share/keyrings")
            .is_dir()
    );
    assert!(inspect(&desktop).windows.is_empty());
    assert_eq!(desktop.end(), None);
}

struct TestDirectory(std::path::PathBuf);

fn test_directory() -> TestDirectory {
    let root = env::temp_dir().join(format!(
        "wpd-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    TestDirectory(root)
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn desktop_command(desktop: &PrivateDesktop, program: &str) -> Command {
    let mut command = Command::new(program);
    let environment = desktop.launch_environment();
    for name in environment.unset {
        command.env_remove(name);
    }
    command.envs(environment.set);
    command
}

fn bus(address: &str) -> Connection {
    BusBuilder::address(address)
        .unwrap()
        .method_timeout(Duration::from_secs(30))
        .build()
        .unwrap()
}

fn accessibility_address(desktop: &PrivateDesktop) -> String {
    let session = bus(desktop.endpoints().session_bus().unwrap());
    Proxy::new(&session, "org.a11y.Bus", "/org/a11y/bus", "org.a11y.Bus")
        .unwrap()
        .call("GetAddress", &())
        .unwrap()
}

/// Whether the desktop's session tells programs to list their elements.
fn accessibility_switch(desktop: &PrivateDesktop) -> bool {
    let session = bus(desktop.endpoints().session_bus().unwrap());
    Proxy::new(&session, "org.a11y.Bus", "/org/a11y/bus", "org.a11y.Status")
        .unwrap()
        .get_property("IsEnabled")
        .unwrap()
}

fn accessible_applications(accessibility: &Connection) -> Vec<(String, OwnedObjectPath)> {
    Proxy::new(
        accessibility,
        "org.a11y.atspi.Registry",
        "/org/a11y/atspi/accessible/root",
        "org.a11y.atspi.Accessible",
    )
    .unwrap()
    .call("GetChildren", &())
    .unwrap()
}

fn launch_gtk(desktop: &PrivateDesktop) -> Child {
    let mut command = desktop_command(desktop, "sh");
    command
        .args([
            "-c",
            "read -r ready && exec python3 -c \"$1\"",
            "_",
            r#"
import gi
gi.require_version("Gtk", "4.0")
from gi.repository import Gtk

def activate(app):
    window = Gtk.ApplicationWindow(application=app, title="Waldo private desktop fixture")
    window.set_child(Gtk.Button(label="Fixture button"))
    window.present()

app = Gtk.Application(application_id="org.example.WaldoPrivateDesktopFixture")
app.connect("activate", activate)
app.run([])
"#,
        ])
        .env("GDK_BACKEND", "wayland")
        .env("GTK_A11Y", "atspi")
        .env("XDG_CONFIG_HOME", desktop.directory())
        .env("XDG_CACHE_HOME", desktop.directory());
    launch_scoped(desktop, command)
}

fn launch_application(desktop: &PrivateDesktop) -> (Child, u32) {
    let pid_file = desktop.directory().join("descendant");
    let mut command = desktop_command(desktop, "sh");
    command.args(["-c", "read -r ready || exit 1; setsid sh -c 'echo $$ > \"$1\"; exec sleep 60' _ \"$1\" & wait", "_"])
        .arg(&pid_file);
    let child = launch_scoped(desktop, command);
    let mut descendant = None;
    wait_until("scoped application to publish its descendant PID", || {
        descendant = fs::read_to_string(&pid_file)
            .ok()
            .and_then(|text| text.trim().parse().ok());
        descendant.is_some()
    });
    (child, descendant.unwrap())
}

fn launch_scoped(desktop: &PrivateDesktop, mut command: Command) -> Child {
    let mut child = command.stdin(Stdio::piped()).spawn().unwrap();
    desktop.adopt_launched(child.id()).unwrap();
    child.stdin.take().unwrap().write_all(b"start\n").unwrap();
    child
}

fn process_has_ended(pid: u32) -> bool {
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat
            .rsplit_once(") ")
            .is_some_and(|(_, fields)| fields.starts_with('Z')),
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

/// One inspection, or nothing where a busy compositor missed its deadline.
fn try_inspect(inspector: &NiriInspector) -> Option<NiriSnapshot> {
    inspector
        .inspect(true)
        .inspect_err(|error| eprintln!("no inspection yet: {error}"))
        .ok()
}

fn inspect(desktop: &PrivateDesktop) -> NiriSnapshot {
    let inspector = NiriInspector::new(desktop.endpoints().clone());
    let mut snapshot = None;
    wait_until("the desktop to answer an inspection", || {
        snapshot = try_inspect(&inspector);
        snapshot.is_some()
    });
    snapshot.unwrap()
}

fn wait_until(description: &str, mut predicate: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !predicate() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {description}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}
