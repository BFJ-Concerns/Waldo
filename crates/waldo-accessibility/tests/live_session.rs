use waldo_accessibility::AccessibilityBackend;
use waldo_endpoints::DesktopEndpoints;

/// The accessibility bus belongs to the graphical session, not to the
/// session bus: a machine reached over SSH has a session bus and no
/// accessibility bus, so the test needs the live Niri session as the other
/// live-session tests do.
#[test]
#[ignore = "requires a live Niri session and its D-Bus session bus"]
fn accessibility_backend_connects_to_the_live_session_bus() {
    AccessibilityBackend::initialise(&DesktopEndpoints::from_process_environment())
        .expect("live AT-SPI backend should initialise");
}
