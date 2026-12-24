use std::{fs, path::Path, process::Command};

use serde_json::Value;
use waldo_verification::PrivateRoot;

const FIXTURE: &str = r#"
import json
import os
from pathlib import Path
import sys
import time

descriptor = {
    "schema_version": 1, "fixture_version": "test", "toolkit": "gtk",
    "display_route": "native_wayland", "seed": 1, "title": "Preflight test",
    "capabilities": dict.fromkeys(
        ["pointer", "keyboard", "text", "scroll", "drag", "delayed_state", "final_consumer_log"], True
    ),
}
if "--probe-api" in sys.argv:
    print(json.dumps(descriptor))
    sys.exit(0)

def path(flag):
    return Path(sys.argv[sys.argv.index(flag) + 1])

mode = os.environ["WALDO_PREFLIGHT_TEST_MODE"]
control = path("--control")
path("--events").write_text('{"unterminated":' if mode == "cut-journal" else "")
if mode == "blocked-quit":
    control.unlink()
    control.mkdir()

# No Niri probe is needed to check the teardown of an invalid fixture.
path("--state").write_text(json.dumps({
    "descriptor": descriptor, "runtime_backend": "test", "recorded_at_unix_ns": 0,
    "sequence": 0, "ready": True, "phase": "", "focused_control": None, "text_length": 0,
    "text_sha256": None, "selection": None, "counters": dict.fromkeys([
        "pointer_moves", "pointer_presses", "pointer_releases", "clicks", "entry_clicks",
        "drags", "horizontal_scrolls", "vertical_scrolls", "key_presses", "key_releases",
        "text_changes", "delayed_completions",
    ], 0),
}))
if mode == "blocked-quit":
    time.sleep(30)
else:
    while json.loads(control.read_text())["sequence"] == 0:
        time.sleep(0.01)
    sys.exit(7 if mode == "bad-exit" else 0)
"#;

#[test]
fn preflight_reports_fixture_exit_journal_and_unconfirmed_cleanup() {
    let root = PrivateRoot::create_scratch("preflight-verdict").unwrap();
    let fixtures = root.create_directory("fixtures").unwrap();
    fs::write(fixtures.join("interaction_gtk.py"), FIXTURE).unwrap();
    for filename in [
        "interaction_common.py",
        "interaction_qt.py",
        "interaction_electron.js",
        "interaction_electron.html",
    ] {
        fs::write(fixtures.join(filename), "").unwrap();
    }

    let retired_flags = [
        "WALDO_VERIFICATION_SAFE_HOTPLUG",
        "WALDO_VERIFICATION_CLIPBOARD_MANAGER",
        "WALDO_VERIFICATION_ATSPI_FOCUS_FIXTURE",
        "WALDO_VERIFICATION_DISPOSABLE_SESSION",
    ];
    for (mode, reason, success, journal_valid) in [
        (
            "bad-exit",
            "fixture exited unsuccessfully: exit status: 7",
            true,
            true,
        ),
        ("cut-journal", "unterminated event line", true, false),
        ("blocked-quit", "fixture cleanup failed", false, false),
    ] {
        let evidence = root.path().join(mode);
        let output = Command::new(env!("CARGO_BIN_EXE_waldo-verification"))
            .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
            .args(["toolkit-preflight"])
            .arg(&evidence)
            .arg("--fixture-directory")
            .arg(&fixtures)
            .arg("--electron")
            .arg(root.path().join("missing-electron"))
            .arg("--seed")
            .arg("1")
            .env_remove("DISPLAY")
            .env_remove("NIRI_SOCKET")
            .env("WAYLAND_DISPLAY", "preflight-test-no-display")
            .env("WALDO_PREFLIGHT_TEST_MODE", mode)
            .envs(retired_flags.map(|flag| (flag, "1")))
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.success(), success, "{mode}: {stderr}");
        if !success {
            assert!(stderr.contains(reason), "{stderr}");
        }

        let read = |name: &str| -> Value {
            serde_json::from_slice(&fs::read(evidence.join(name)).unwrap()).unwrap()
        };
        let result = read("toolkits/gtk/result.json");
        assert!(
            result["limitation"].as_str().unwrap().contains(reason),
            "{result}"
        );
        // A clean-up that failed is added to what the inspection found.
        assert!(
            result["limitation"]
                .as_str()
                .unwrap()
                .contains("fixture inspection failed: phase cannot be empty"),
            "{result}"
        );
        assert_eq!(result["cleanup_complete"], success);
        assert_eq!(result["event_log_valid"], journal_valid);
        let matrix = read("matrix-admission.json");
        for (dimension, value) in [
            ("toolkit", "gtk"),
            ("layout_change", "hot_plug"),
            ("clipboard", "manager_present"),
            ("accessibility", "successful_focus"),
            ("lifecycle", "disruptive_session"),
        ] {
            let cell = matrix["cells"]
                .as_array()
                .unwrap()
                .iter()
                .find(|cell| cell["dimension"] == dimension && cell["value"] == value)
                .unwrap();
            assert_eq!(cell["outcome"], "unavailable", "{cell}");
        }
        let environment = read("environment.json");
        for flag in retired_flags {
            assert!(environment["variables"].get(flag).is_none());
        }
    }
}
