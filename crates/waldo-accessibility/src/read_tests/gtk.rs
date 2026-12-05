use std::{
    env, fs,
    io::Write as _,
    path::PathBuf,
    process::{Child, Command, Stdio},
};

use waldo_private_desktop::{DesktopSpec, PrivateDesktop};

use super::*;

const FIXTURE: &str = include_str!("../../tests/fixtures/removable_button.py");

#[test]
#[ignore = "requires a private desktop, GTK 4 and French GLib messages"]
fn a_removed_gtk_element_is_stale_with_a_french_dbus_reply() {
    let directory =
        TestDirectory(nix::unistd::mkdtemp(&env::temp_dir().join("waldo-gtk-XXXXXX")).unwrap());
    let desktop =
        PrivateDesktop::start(&DesktopSpec::in_directory(directory.0.join("desktop"))).unwrap();
    let environment = desktop.launch_environment();
    let mut command = Command::new("python3");
    for name in environment.unset {
        command.env_remove(name);
    }
    let mut fixture = Fixture(
        command
            .envs(environment.set)
            .args(["-u", "-c", FIXTURE])
            .env("GDK_BACKEND", "wayland")
            .env("GTK_A11Y", "atspi")
            .env("LC_ALL", "fr_FR.UTF-8")
            .env("LANGUAGE", "fr")
            .stdin(Stdio::piped())
            .spawn()
            .expect("start the French GTK fixture"),
    );

    let backend = AccessibilityBackend::initialise(desktop.endpoints()).unwrap();
    let connection = backend.connection().unwrap();
    let bus = Bus::uncancelled(&connection);
    let pid = fixture.0.id();
    let (application, button) = fixture.until("register its button", || {
        let application = registry_children(&bus)
            .unwrap()
            .iter()
            .filter_map(object_key)
            .find(|key| peer_pid(&bus, &key.name).unwrap() == Some(pid))?;
        let objects = |key: &ObjectKey| {
            proxy(&bus, key, ACCESSIBLE)
                .unwrap()
                .call::<_, _, Vec<ObjectRefOwned>>("GetChildren", &())
                .unwrap()
                .iter()
                .filter_map(object_key)
                .collect::<Vec<_>>()
        };
        let button = objects(&application).iter().flat_map(objects).find(|key| {
            proxy(&bus, key, ACCESSIBLE)
                .unwrap()
                .get_property::<String>("Name")
                .as_deref()
                .is_ok_and(|name| name == "Waldo removable button")
        })?;
        Some((application, button))
    });

    let accessible = proxy(&bus, &button, ACCESSIBLE).unwrap();
    assert!(
        accessible.call::<_, _, String>("GetRoleName", &()).is_ok(),
        "the fixture button must answer before it is removed"
    );
    let handle = backend.state.lock().unwrap().registry.handle_for(
        button.clone(),
        application.clone(),
        None,
    );

    fixture.remove_button();
    let error = fixture.until("unregister its button", || {
        accessible.call::<_, _, String>("GetRoleName", &()).err()
    });
    assert_eq!(
        dbus_error_name(&error).as_deref(),
        Some("org.freedesktop.DBus.Error.UnknownMethod"),
        "{error:?}"
    );
    assert!(
        error.to_string().contains("n’existe pas"),
        "GLib must answer in French: {error}"
    );
    assert_eq!(
        peer_pid(&bus, &application.name).unwrap(),
        Some(pid),
        "the GTK application must still own its bus name"
    );

    let error = backend
        .execute_accessibility(&handle, &invoke(), &token())
        .unwrap_err();
    assert!(matches!(error, ActionExecutionFailure::NotExecuted { .. }));
    assert_eq!(error.error().code, ErrorCode::StaleAccessibilityTarget);

    drop(fixture);
    assert_eq!(desktop.end(), None);
}

struct TestDirectory(PathBuf);

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Fixture(Child);

impl Fixture {
    fn remove_button(&mut self) {
        self.0
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"remove\n")
            .unwrap();
    }

    fn until<T>(&mut self, step: &str, mut ready: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                panic!("GTK fixture exited with {status} before it could {step}");
            }
            if let Some(value) = ready() {
                return value;
            }
            assert!(
                Instant::now() < deadline,
                "GTK fixture did not {step} before the deadline"
            );
            thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
