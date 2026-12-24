use std::{path::Path, process::Command};

use waldo_verification::PrivateRoot;

#[test]
fn qt_entry_reports_each_button_transition_and_names_its_control() {
    let fixture_directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures");
    let root = PrivateRoot::create_scratch("qt-entry").unwrap();
    let output = Command::new("python3")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("PYTHONPATH", fixture_directory)
        .arg("-c")
        .arg(
            r#"
import json
import os
import sys
from pathlib import Path

try:
    from PySide6.QtCore import Qt
    from PySide6.QtTest import QTest
    from PySide6.QtWidgets import QApplication
except ModuleNotFoundError as error:
    if error.name != "PySide6":
        raise
    sys.exit(77)

root = Path(sys.argv[1])
sys.argv = ["interaction_qt.py", "--seed", "1",
            "--state", str(root / "state.json"), "--events", str(root / "events.json"),
            "--control", str(root / "control.json")]
from interaction_qt import OPTIONS, QtInteractionFixture

# Run the shipping event filter on real widgets without a compositor.
os.environ["QT_QPA_PLATFORM"] = "offscreen"
app = QApplication([])
fixture = QtInteractionFixture(OPTIONS)
fixture.show()
app.processEvents()

def check(presses, releases, clicks, events):
    counters = json.loads(Path(OPTIONS.state).read_text())["counters"]
    assert counters["pointer_presses"] == presses, counters
    assert counters["pointer_releases"] == releases, counters
    assert counters["entry_clicks"] == clicks, counters
    journal = [json.loads(line) for line in Path(OPTIONS.events).read_text().splitlines()]
    button_events = [(event["kind"], event["control"]) for event in journal
                     if event["kind"] in ("pointer_pressed", "pointer_released")]
    assert button_events == events, button_events

try:
    QTest.mousePress(fixture.entry, Qt.MouseButton.LeftButton)
    entry_press = ("pointer_pressed", "text-entry")
    entry_release = ("pointer_released", "text-entry")
    check(1, 0, 0, [entry_press])
    QTest.mouseRelease(fixture.entry, Qt.MouseButton.LeftButton)
    check(1, 1, 1, [entry_press, entry_release])
    QTest.mouseClick(fixture.surface, Qt.MouseButton.LeftButton)
    check(2, 2, 1, [entry_press, entry_release,
                    ("pointer_pressed", "interaction-surface"),
                    ("pointer_released", "interaction-surface")])
finally:
    fixture.window.close()
    app.processEvents()
"#,
        )
        .arg(root.path())
        .output()
        .unwrap();
    if output.status.code() == Some(77) {
        eprintln!("Qt fixture test skipped: PySide6 is unavailable");
        return;
    }
    assert!(
        output.status.success(),
        "Qt fixture test exited with {}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}
