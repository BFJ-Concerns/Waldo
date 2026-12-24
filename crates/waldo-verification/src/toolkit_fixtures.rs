//! The interaction fixtures every toolkit phase runs, how each is launched,
//! and what admits one to the campaign.

use std::{
    path::Path,
    process::{Command, Stdio},
};

use waldo_verification::{DisplayRoute, FixtureToolkit};

use crate::toolkit_preflight::ToolkitPreflight;

#[derive(Clone, Copy, Debug)]
pub(crate) struct FixtureSpec {
    pub name: &'static str,
    pub toolkit: FixtureToolkit,
    pub display_route: DisplayRoute,
    pub script: &'static str,
    pub runner: Runner,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Runner {
    Python,
    Electron,
}

pub(crate) const SPECS: [FixtureSpec; 4] = [
    FixtureSpec {
        name: "gtk",
        toolkit: FixtureToolkit::Gtk,
        display_route: DisplayRoute::NativeWayland,
        script: "interaction_gtk.py",
        runner: Runner::Python,
    },
    FixtureSpec {
        name: "qt",
        toolkit: FixtureToolkit::Qt,
        display_route: DisplayRoute::NativeWayland,
        script: "interaction_qt.py",
        runner: Runner::Python,
    },
    FixtureSpec {
        name: "electron",
        toolkit: FixtureToolkit::Electron,
        display_route: DisplayRoute::NativeWayland,
        script: "interaction_electron.js",
        runner: Runner::Electron,
    },
    FixtureSpec {
        name: "xwayland",
        toolkit: FixtureToolkit::Xwayland,
        display_route: DisplayRoute::Xwayland,
        script: "interaction_qt.py",
        runner: Runner::Python,
    },
];

/// The backend a fixture reports when it runs on its display route: GTK's
/// display class and Qt's platform name, which each toolkit reads from the
/// connection it made, and for Electron the Ozone platform it was asked
/// for, which its JavaScript cannot read back.
pub(crate) fn expected_backend(toolkit: FixtureToolkit, route: DisplayRoute) -> &'static str {
    match (toolkit, route) {
        (_, DisplayRoute::Xwayland) => "xcb",
        (FixtureToolkit::Gtk, _) => "GdkWaylandDisplay",
        (FixtureToolkit::Electron, _) => "ozone-wayland",
        (FixtureToolkit::Qt | FixtureToolkit::Xwayland, _) => "wayland",
    }
}

/// Has a fixture's toolkit speak English whatever the session's language,
/// since the circuits find some controls by the names it gives their actions.
pub(crate) fn in_english(command: &mut Command) -> &mut Command {
    command.env("LC_ALL", "C.UTF-8").env_remove("LANGUAGE")
}

impl FixtureSpec {
    /// The command running this fixture on its runner and display route,
    /// with `seed`; each phase adds its own state and control arguments.
    pub(crate) fn command(
        self,
        fixture_directory: &Path,
        python: &Path,
        electron: &Path,
        seed: u64,
    ) -> Command {
        let mut command = match self.runner {
            Runner::Python => {
                let mut command = Command::new(python);
                command.env("PYTHONDONTWRITEBYTECODE", "1");
                command
            }
            Runner::Electron => {
                let mut command = Command::new(electron);
                // Chromium selects Ozone before the fixture's JavaScript runs.
                command.arg("--ozone-platform=wayland");
                command
            }
        };
        in_english(&mut command)
            .arg(fixture_directory.join(self.script))
            .args(["--seed", &seed.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        if self.toolkit == FixtureToolkit::Gtk {
            command.env("GDK_BACKEND", "wayland");
        }
        if self.display_route == DisplayRoute::Xwayland {
            command.args(["--display-route", "xwayland"]);
        }
        command
    }
}

impl ToolkitPreflight {
    /// Whether this fixture reached every oracle on its requested route,
    /// which admits it to the scenarios and the final campaign alike. The
    /// route must be seen from outside the fixture as well as reported by
    /// it: a native Wayland window must be the fixture's own client in
    /// Niri, and an X11 window must be the bridge's there and listed by the
    /// X server.
    pub(crate) fn admitted(&self) -> bool {
        let route_seen = match self.display_route {
            DisplayRoute::NativeWayland => self.window_owned_by_fixture == Some(true),
            DisplayRoute::Xwayland => {
                self.window_owned_by_fixture == Some(false)
                    && self.x11_root_window_seen == Some(true)
            }
        };
        self.descriptor_valid
            && self.final_consumer_ready
            && self.event_log_valid
            && self.compositor_window_seen
            && self.cleanup_complete
            && self.limitation.is_none()
            && route_seen
            && self.runtime_backend.as_deref()
                == Some(expected_backend(self.toolkit, self.display_route))
    }
}

#[cfg(test)]
mod tests {
    use std::{ffi::OsStr, path::Path};

    use waldo_verification::{DisplayRoute, FixtureToolkit};

    use super::{Runner, SPECS};
    use crate::toolkit_preflight::ToolkitPreflight;

    fn preflight(toolkit: FixtureToolkit, backend: &str) -> ToolkitPreflight {
        ToolkitPreflight {
            toolkit,
            display_route: DisplayRoute::NativeWayland,
            descriptor_valid: true,
            runtime_backend: Some(backend.to_owned()),
            graphical_launch_attempted: true,
            final_consumer_ready: true,
            event_log_valid: true,
            event_count: 1,
            event_log_sha256: None,
            compositor_window_seen: true,
            window_owned_by_fixture: Some(true),
            x11_root_window_seen: None,
            cleanup_complete: true,
            limitation: None,
            evidence: Vec::new(),
        }
    }

    #[test]
    fn electron_selects_wayland_before_loading_the_fixture() {
        let spec = SPECS
            .iter()
            .find(|spec| spec.runner == Runner::Electron)
            .unwrap();
        let command = spec.command(
            Path::new("fixtures"),
            Path::new("python3"),
            Path::new("electron"),
            42,
        );
        assert_eq!(
            command.get_args().take(2).collect::<Vec<_>>(),
            [
                OsStr::new("--ozone-platform=wayland"),
                OsStr::new("fixtures/interaction_electron.js"),
            ],
        );
        let environment = command.get_envs().collect::<Vec<_>>();
        assert!(environment.contains(&(OsStr::new("LC_ALL"), Some(OsStr::new("C.UTF-8")))));
        assert!(environment.contains(&(OsStr::new("LANGUAGE"), None)));
    }

    #[test]
    fn a_route_is_admitted_only_where_it_was_seen_from_outside_the_fixture() {
        let mut electron = preflight(FixtureToolkit::Electron, "ozone-wayland");
        assert!(electron.admitted());
        electron.window_owned_by_fixture = Some(false);
        assert!(!electron.admitted());
        electron.window_owned_by_fixture = None;
        assert!(!electron.admitted());

        let mut xwayland = preflight(FixtureToolkit::Xwayland, "xcb");
        xwayland.display_route = DisplayRoute::Xwayland;
        xwayland.window_owned_by_fixture = Some(false);
        xwayland.x11_root_window_seen = Some(true);
        assert!(xwayland.admitted());
        xwayland.x11_root_window_seen = Some(false);
        assert!(!xwayland.admitted());
        xwayland.x11_root_window_seen = Some(true);
        xwayland.window_owned_by_fixture = Some(true);
        assert!(!xwayland.admitted());
    }

    #[test]
    fn a_fixture_with_a_cleanup_failure_is_unavailable_even_if_reaped() {
        let mut gtk = preflight(FixtureToolkit::Gtk, "GdkWaylandDisplay");
        assert!(gtk.admitted());
        gtk.limitation = Some("fixture exited unsuccessfully: exit status: 7".into());
        assert!(!gtk.admitted());
    }

    #[test]
    fn a_native_fixture_running_through_xwayland_is_not_admitted() {
        assert!(preflight(FixtureToolkit::Qt, "wayland").admitted());
        assert!(!preflight(FixtureToolkit::Qt, "xcb").admitted());
        assert!(preflight(FixtureToolkit::Gtk, "GdkWaylandDisplay").admitted());
        assert!(!preflight(FixtureToolkit::Gtk, "GdkX11Display").admitted());
    }
}
