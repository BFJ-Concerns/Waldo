use waldo_accessibility::AccessibilityBackend;
use waldo_endpoints::DesktopEndpoints;

#[test]
fn accessibility_backend_connects_to_the_live_session_bus() {
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() {
        return;
    }

    AccessibilityBackend::initialise(&DesktopEndpoints::from_process_environment())
        .expect("live AT-SPI backend should initialise");
}
