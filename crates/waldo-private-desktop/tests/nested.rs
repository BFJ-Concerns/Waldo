use std::{
    fs,
    io::Write,
    os::unix::fs::DirBuilderExt,
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};

use waldo_niri::NiriInspector;
use waldo_private_desktop::{DesktopSpec, PrivateDesktop, limitation};
use zbus::{
    blocking::{Connection, Proxy, connection::Builder as BusBuilder},
    zvariant::OwnedObjectPath,
};

static NEXT: AtomicU64 = AtomicU64::new(1);

#[test]
fn independent_desktops_have_a_seat_output_and_buses_and_end_their_applications() {
    if let Some(reason) = limitation() {
        eprintln!("private desktops unavailable: {reason}");
        return;
    }
    let root = std::env::temp_dir().join(format!(
        "wpd-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    let root = TestDirectory(root);
    let first = PrivateDesktop::start(&DesktopSpec::in_directory(root.0.join("one"))).unwrap();
    let second = PrivateDesktop::start(&DesktopSpec::in_directory(root.0.join("two"))).unwrap();
    let third = PrivateDesktop::start(&DesktopSpec::in_directory(root.0.join("three"))).unwrap();

    let mut buses = std::collections::BTreeSet::new();
    let mut accessibility_buses = std::collections::BTreeSet::new();
    for desktop in [&first, &second, &third] {
        let snapshot = NiriInspector::new(desktop.endpoints().clone())
            .inspect(true)
            .unwrap();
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
    }

    let mut gtk = launch_gtk_if_installed(&first);
    if gtk.is_some() {
        let inspector = NiriInspector::new(first.endpoints().clone());
        wait_until(|| {
            inspector
                .inspect(true)
                .unwrap()
                .windows
                .iter()
                .any(|window| window.title.as_deref() == Some("Waldo private desktop fixture"))
        });
        let accessibility = bus(&accessibility_address(&first));
        wait_until(|| !accessible_applications(&accessibility).is_empty());
        assert!(
            NiriInspector::new(second.endpoints().clone())
                .inspect(true)
                .unwrap()
                .windows
                .is_empty()
        );
    }

    let (mut application, descendant) = launch_application(&first);
    let (mut outside, outside_descendant) = launch_application(&second);
    let first_directory = first.directory().to_owned();
    let first_wayland = first.endpoints().wayland_socket().unwrap().to_owned();
    assert_eq!(first.end(), None);
    assert!(!first_directory.exists());
    assert!(std::os::unix::net::UnixStream::connect(first_wayland).is_err());
    assert!(!application.wait().unwrap().success());
    wait_until(|| process_has_ended(descendant));
    assert!(outside.try_wait().unwrap().is_none());
    if let Some(gtk) = &mut gtk {
        assert!(!gtk.wait().unwrap().success());
    }
    assert!(second.endpoints().connect_wayland().is_ok());
    assert!(third.endpoints().connect_wayland().is_ok());
    assert_eq!(second.end(), None);
    assert!(!outside.wait().unwrap().success());
    wait_until(|| process_has_ended(outside_descendant));
    assert_eq!(third.end(), None);
}

#[test]
fn failed_start_removes_its_runtime_directory() {
    if limitation().is_some() {
        return;
    }
    let root = std::env::temp_dir().join(format!(
        "wpd-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    let root = TestDirectory(root);
    let directory = root.0.join("failed");
    let mut spec = DesktopSpec::in_directory(&directory);
    spec.output_width = u32::MAX;
    assert!(PrivateDesktop::start(&spec).is_err());
    assert!(!directory.exists());
}

#[test]
fn sigkill_of_the_controller_stops_the_desktop_and_its_detached_application() {
    if let Some(reason) = limitation() {
        eprintln!("private desktops unavailable: {reason}");
        return;
    }
    let root = std::env::temp_dir().join(format!(
        "wpd-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    let root = TestDirectory(root);
    let directory = root.0.join("crash");
    let ready = root.0.join("ready");
    let mut controller = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "serve_desktop_until_killed"])
        .env("WALDO_TEST_CRASH_ROOT", &root.0)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let keep_open = controller.stdin.take().unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let (application, descendant) = loop {
        if let Ok(text) = fs::read_to_string(&ready)
            && let Some((application, descendant)) = text
                .strip_suffix('\n')
                .and_then(|text| text.split_once(' '))
        {
            break (
                application.parse::<u32>().unwrap(),
                descendant.parse::<u32>().unwrap(),
            );
        }
        if Instant::now() >= deadline || controller.try_wait().unwrap().is_some() {
            drop(keep_open);
            let status = controller.wait().unwrap();
            panic!("desktop subprocess failed to start: {status}");
        }
        thread::sleep(Duration::from_millis(25));
    };
    assert!(!process_has_ended(application));
    assert!(!process_has_ended(descendant));
    let cgroup = fs::read_to_string(format!("/proc/{application}/cgroup")).unwrap();
    let scope = cgroup.trim().rsplit('/').next().unwrap();
    assert!(scope.starts_with(&format!("waldo-desktop-{}-", controller.id())));
    controller.kill().unwrap();
    controller.wait().unwrap();
    drop(keep_open);

    let deadline = Instant::now() + Duration::from_secs(10);
    while directory.exists() || !process_has_ended(application) || !process_has_ended(descendant) {
        if Instant::now() >= deadline {
            let _ = Command::new("systemctl")
                .env_remove("DBUS_SESSION_BUS_ADDRESS")
                .args(["--user", "stop", scope])
                .status();
            panic!("controller death left its private desktop or application running");
        }
        thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn serve_desktop_until_killed() {
    let Some(root) = std::env::var_os("WALDO_TEST_CRASH_ROOT") else {
        return;
    };
    let root = std::path::PathBuf::from(root);
    let desktop = PrivateDesktop::start(&DesktopSpec::in_directory(root.join("crash"))).unwrap();
    let (mut application, descendant) = launch_application(&desktop);
    fs::write(
        root.join("ready"),
        format!("{} {descendant}\n", application.id()),
    )
    .unwrap();
    // The parent normally kills this process. A closed test pipe also lets
    // it exit cleanly if the parent fails or times out before killing it.
    std::io::copy(&mut std::io::stdin(), &mut std::io::sink()).unwrap();
    assert_eq!(desktop.end(), None);
    application.wait().unwrap();
}

struct TestDirectory(std::path::PathBuf);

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
        .method_timeout(Duration::from_secs(2))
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

fn launch_gtk_if_installed(desktop: &PrivateDesktop) -> Option<Child> {
    let available = desktop_command(desktop, "python3")
        .args([
            "-c",
            "import gi; gi.require_version('Gtk', '4.0'); from gi.repository import Gtk",
        ])
        .output()
        .is_ok_and(|output| output.status.success());
    if !available {
        eprintln!("GTK window check skipped: Python GTK 4 bindings are unavailable");
        return None;
    }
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
    Some(launch_scoped(desktop, command))
}

fn launch_application(desktop: &PrivateDesktop) -> (Child, u32) {
    let pid_file = desktop.directory().join("descendant");
    let mut command = desktop_command(desktop, "sh");
    command.args(["-c", "read -r ready || exit 1; setsid sh -c 'echo $$ > \"$1\"; exec sleep 60' _ \"$1\" & wait", "_"])
        .arg(&pid_file);
    let child = launch_scoped(desktop, command);
    let mut descendant = None;
    wait_until(|| {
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

fn wait_until(mut predicate: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !predicate() {
        assert!(Instant::now() < deadline, "timed out");
        thread::sleep(Duration::from_millis(20));
    }
}
