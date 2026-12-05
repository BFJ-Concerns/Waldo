"""Exercise the gate's session dispatch without a compositor or a build."""

import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

REPO = Path(__file__).resolve().parents[2]


class GateSessionTests(unittest.TestCase):
    def run_gate(self, *args, start_session=False, python_status=0, python_fixture=None):
        with tempfile.TemporaryDirectory() as directory:
            commands = Path(directory)
            cargo = commands / "cargo"
            cargo.write_text("""#!/usr/bin/env bash
if [[ "$1" == run ]]; then
    if [[ "$START_SESSION" == false ]]; then
        echo 'Could not start the test desktop' >&2
        exit 1
    fi
    while [[ "$1" != -- ]]; do shift; done
    shift 2
    export NIRI_SOCKET=fake-niri WAYLAND_DISPLAY=fake-wayland
    exec "$@"
fi
previous=
for arg; do
    if [[ "$arg" == -- ]]; then
        printf 'test %s ... ok\n' "$previous"
        exit
    fi
    previous="$arg"
done
exit 2
""")
            python = commands / "test-python"
            python.write_text("""#!/bin/sh
printf 'Python suite (Niri=%s, Wayland=%s)\n' "$NIRI_SOCKET" "$WAYLAND_DISPLAY"
exit "$PYTHON_STATUS"
""")
            for script in (cargo, python):
                script.chmod(0o755)
            environment = os.environ | {
                "PATH": f"{commands}:{os.environ['PATH']}",
                "START_SESSION": str(start_session).lower(),
                "PYTHON_STATUS": str(python_status),
                "WALDO_GATE_PYTHON": str(python),
                "NIRI_SOCKET": "",
                "WAYLAND_DISPLAY": "partial-environment",
                "DBUS_SESSION_BUS_ADDRESS": "",
            }
            environment.pop("WALDO_GATE_SESSION_DONE", None)
            gate = REPO / "scripts/gate"
            if python_fixture is not None:
                fixture_root = commands / "fixture"
                suite = fixture_root / "scripts/tests"
                suite.mkdir(parents=True)
                gate = Path(shutil.copy2(gate, suite.parent / "gate"))
                (suite / "test_sample.py").write_text(python_fixture)
                environment["WALDO_GATE_PYTHON"] = sys.executable
            return subprocess.run(
                [str(gate), "--session-tests", *args],
                env=environment, capture_output=True, text=True, timeout=10,
            )

    def test_all_reports_session_start_failure_and_runs_python(self):
        result = self.run_gate("--all", python_status=1)
        self.assertEqual(result.returncode, 1)
        self.assertIn("Could not start the test desktop", result.stderr)
        self.assertIn("Python suite (Niri=, Wayland=)", result.stdout)
        self.assertIn("Gate failed at: disposable Niri session Python launcher tests", result.stderr)

    def test_fail_fast_stops_at_session_start_failure(self):
        result = self.run_gate()
        self.assertEqual(result.returncode, 1)
        self.assertIn("Gate failed at: disposable Niri session", result.stderr)
        self.assertNotIn("Python suite", result.stdout)

    def test_failed_python_suite_in_disposable_session_runs_once(self):
        result = self.run_gate("--all", start_session=True, python_status=1)
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout.count("Python suite"), 1)
        self.assertIn("Python suite (Niri=fake-niri, Wayland=fake-wayland)", result.stdout)
        self.assertIn("Gate failed at: Python launcher tests", result.stderr)
        self.assertEqual(result.stdout.count("Test omissions:"), 1)
        summary = result.stdout.split("Test omissions:")[1]
        self.assertIn(
            "Omitted accessibility_backend_connects_to_the_live_session_bus "
            "(missing session variables: DBUS_SESSION_BUS_ADDRESS)",
            summary,
        )

    def test_python_skip_reaches_summary_before_the_suite_finishes(self):
        result = self.run_gate(
            "--all",
            start_session=True,
            python_fixture="""import os
import unittest

class Sample(unittest.TestCase):
    @unittest.skip("fixture unavailable")
    def test_a_skipped(self):
        pass

    def test_b_interrupted(self):
        os._exit(1)
""",
        )
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout.count("Test omissions:"), 1)
        summary = result.stdout.split("Test omissions:")[1]
        self.assertIn("Omitted test_sample.Sample.test_a_skipped (fixture unavailable)", summary)
        self.assertIn("Omitted accessibility_backend_connects_to_the_live_session_bus", summary)


if __name__ == "__main__":
    unittest.main()
