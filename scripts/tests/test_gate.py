"""Exercise the gate's session dispatch and its account of tests without a
compositor or a build."""

import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

REPO = Path(__file__).resolve().parents[2]


OPT_IN = "a_completed_read_returns_the_owners_exact_bytes"
LISTED = "runtime::tests::the_nested_compositor_accepts_its_configuration"


class GateAccountTests(unittest.TestCase):
    """A full run, on a machine with none of the desktop prerequisites."""

    def run_gate(self, ignored, *args, workspace_status=0):
        with tempfile.TemporaryDirectory() as directory:
            commands = Path(directory)
            cargo = commands / "cargo"
            cargo.write_text("""#!/usr/bin/env bash
case "$1 $2" in
    'test --workspace') printf '%s' "$WORKSPACE_TESTS"; exit "$WORKSPACE_STATUS" ;;
    test*) printf 'test %s ... ok\\n' "${@: -4:1}" ;;
esac
""")
            for name in ("systemd-analyze", "test-python", "niri"):
                (commands / name).write_text("#!/bin/sh\n")
            for script in commands.iterdir():
                script.chmod(0o755)
            environment = os.environ | {
                "PATH": f"{commands}:{os.environ['PATH']}",
                "WORKSPACE_TESTS": "".join(
                    f"test {name} ... ignored{reason}\n" for name, reason in ignored
                ) + "test ran ... ok\n",
                "WORKSPACE_STATUS": str(workspace_status),
                "WALDO_GATE_PYTHON": str(commands / "test-python"),
                "WALDO_GATE_REQUIRE_PRIVATE_DESKTOPS": "0",
                "WALDO_GATE_REQUIRE_FIXTURE_WINDOWS": "0",
                "NIRI_SOCKET": "fake-niri",
                "WAYLAND_DISPLAY": "fake-wayland",
                "XDG_RUNTIME_DIR": directory,
            }
            environment.pop("WALDO_GATE_SESSION_DONE", None)
            result = subprocess.run(
                [str(REPO / "scripts/gate"), *args],
                env=environment, capture_output=True, text=True, timeout=60,
            )
            return result, result.stdout.split("Test omissions:")[1]

    def test_ignored_tests_the_gate_runs_or_lists_pass(self):
        result, summary = self.run_gate([(LISTED, ", requires the Niri binary"), (OPT_IN, "")])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Gate passed.", result.stdout)
        self.assertNotIn(LISTED, summary)
        self.assertIn(OPT_IN, summary)

    def test_an_ignored_test_nobody_added_to_the_gate_fails_it_by_name(self):
        for reason, named in ((", requires a private desktop", "requires a private desktop"),
                              ("", "no reason given")):
            with self.subTest(reason=reason):
                result, summary = self.run_gate([(LISTED, ""), ("module::tests::lost", reason)])
                self.assertEqual(result.returncode, 1)
                self.assertIn(
                    "Gate failed at: every ignored test accounted for", result.stderr)
                self.assertIn(
                    f"Omitted module::tests::lost (never run by this gate; ignored by Cargo: {named})",
                    summary,
                )

    def test_a_second_ignored_test_of_a_name_the_gate_runs_is_not_taken_for_it(self):
        result, summary = self.run_gate([(LISTED, ""), (LISTED, ", another crate's")])
        self.assertEqual(result.returncode, 1)
        self.assertEqual(summary.count(f"Omitted {LISTED} "), 1)

    def test_a_run_stopped_by_a_failure_names_the_tests_it_never_reached(self):
        result, summary = self.run_gate([(LISTED, "")], workspace_status=1)
        self.assertEqual(result.returncode, 1)
        self.assertIn("Gate failed at: cargo test", result.stderr)
        self.assertIn(f"Omitted {LISTED} (never run by this gate", summary)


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
