use waldo_accessibility::AccessibilityBackend;
use waldo_endpoints::DesktopEndpoints;

/// The accessibility bus belongs to the graphical session, not to the
/// session bus: a machine reached over SSH has a session bus and no
/// accessibility bus, so the test needs the live Niri session as the other
/// live-session tests do.
#[test]
fn accessibility_backend_connects_to_the_live_session_bus() {
    if std::env::var_os("NIRI_SOCKET").is_none()
        || std::env::var_os("WAYLAND_DISPLAY").is_none()
        || std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none()
    {
        eprintln!(
            "skipped: no live Niri session (NIRI_SOCKET, WAYLAND_DISPLAY and \
             DBUS_SESSION_BUS_ADDRESS needed)"
        );
        return;
    }

    AccessibilityBackend::initialise(&DesktopEndpoints::from_process_environment())
        .expect("live AT-SPI backend should initialise");
}
