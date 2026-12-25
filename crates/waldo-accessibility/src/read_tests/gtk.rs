use std::{
    env, fs,
    io::{BufRead as _, BufReader, Write as _},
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
            .stdout(Stdio::piped())
            .spawn()
            .expect("start the French GTK fixture"),
    );

    let backend = AccessibilityBackend::initialise(desktop.endpoints()).unwrap();
    let connection = backend.connection().unwrap();
    let bus = Bus::uncancelled(&connection);
    let pid = fixture.0.id();
    let (application, button) = fixture.until("register its button", || {
        // A read the application is slow to answer is asked again.
        let application = registry_children(&bus)
            .ok()?
            .iter()
            .filter_map(object_key)
            .find(|key| matches!(peer_pid(&bus, &key.name), Ok(Some(peer)) if peer == pid))?;
        let objects = |key: &ObjectKey| {
            proxy(&bus, key, ACCESSIBLE)
                .unwrap()
                .call::<_, _, Vec<ObjectRefOwned>>("GetChildren", &())
                .unwrap_or_default()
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
    let source = BusSource {
        bus,
        endpoints: desktop.endpoints(),
    };
    assert!(matches!(source.exists(&button), Ok(true)));
    let handle = backend.state.lock().unwrap().registry.handle_for(
        button.clone(),
        application.clone(),
        &window(),
        None,
    );

    fixture.remove_button();
    let error = fixture.until("unregister its button", || {
        accessible
            .call::<_, _, String>("GetRoleName", &())
            .err()
            .filter(|error| matches!(error, zbus::Error::MethodError(..)))
    });
    assert_eq!(
        dbus_error_name(&error).as_deref(),
        Some("org.freedesktop.DBus.Error.UnknownMethod"),
        "{error:?}"
    );
    // A removed widget can leave a path without the Accessible interface,
    // or leave no path at all. Use GLib's catalogue for either reply.
    let [missing_object, missing_interface] = fixture.translations();
    assert_ne!(
        missing_object, "Object does not exist at path “%s”",
        "the fixture must load French GLib messages"
    );
    let path = button.path.as_str();
    let expected = [
        missing_object.replace("%1$s", path).replace("%s", path),
        missing_interface
            .replace("%1$s", ACCESSIBLE)
            .replace("%2$s", path)
            .replacen("%s", ACCESSIBLE, 1)
            .replacen("%s", path, 1),
    ];
    assert!(
        matches!(&error, zbus::Error::MethodError(_, Some(reply), _) if expected.contains(reply)),
        "expected one of GLib's catalogue replies {expected:?}, got {error:?}"
    );
    assert_eq!(
        peer_pid(&bus, &application.name).unwrap(),
        Some(pid),
        "the GTK application must still own its bus name"
    );
    assert!(
        matches!(source.exists(&button), Ok(false)),
        "a snapshot must be able to learn that the button is gone"
    );

    let error = backend
        .execute_accessibility(&handle, &invoke(), &[&window()], &|_| Ok(()), &token())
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

    fn translations(&mut self) -> [String; 2] {
        let output = self.0.stdout.take().unwrap();
        let mut lines = BufReader::new(output).lines();
        std::array::from_fn(|_| lines.next().expect("GLib catalogue reply").unwrap())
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
