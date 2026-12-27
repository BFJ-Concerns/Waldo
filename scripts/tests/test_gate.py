"""Exercise the gate's session dispatch and its account of tests without a
compositor or a build."""

import os
from pathlib import Path
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import unittest

REPO = Path(__file__).resolve().parents[2]


OPT_IN = "a_completed_read_returns_the_owners_exact_bytes"
LISTED = "runtime::tests::the_nested_compositor_accepts_its_configuration"
WORKSPACE = "the workspace suite, cargo test --workspace"
PYTHON = "the Python launcher tests, scripts/tests"


def tests_run_by(function):
    """The tests one function of the gate runs, in order."""
    gate = (REPO / "scripts/gate").read_text()
    body = re.search(rf"^{function}\(\) {{\n(.*?)^}}", gate, re.M | re.S)[1]
    return re.findall(r"^ +(?:test_with_prerequisites|private_desktop_cleanup_test) (\S+)", body, re.M)


FIXTURES = tests_run_by("test_fixtures")
PRIVATE = tests_run_by("test_private_desktops")
LIVE = tests_run_by("test_live_session")


class GateRunner(unittest.TestCase):
    def run_gate(self, ignored, *args, workspace_status=0, fails="", hangs="",
                 leaves_out="", commands=None, path=None, **variables):
        """Run the gate with a cargo whose command holding `fails` fails, and
        interrupt it at the one holding `hangs`. The test named `leaves_out`
        says that it did not try two browsers. `commands` adds others by
        name, each the body of a shell script. Programs of no other name are
        looked for on `path`, or on this process's own."""
        with tempfile.TemporaryDirectory() as directory:
            programs = Path(directory)
            cargo = programs / "cargo"
            cargo.write_text("""#!/usr/bin/env bash
if [[ -n "$FAILS" && " $* " == *" $FAILS "* ]]; then exit 1; fi
if [[ -n "$HANGS" && " $* " == *" $HANGS "* ]]; then 
    : >"$REACHED"
    while [[ -e "$REACHED" ]]; do command -p sleep 0.05; done
    exit 1
fi
case "$1 $2" in
    'test --workspace') printf '%s' "$WORKSPACE_TESTS"; exit "$WORKSPACE_STATUS" ;;
    test*)
        if [[ "${@: -4:1}" == "$LEAVES_OUT" ]]; then
            printf 'chromium\\tno sandbox here\\nelectron40\\tno display\\n' >>"$WALDO_TEST_LEFT_OUT"
        fi
        printf 'test %s ... ok\\n' "${@: -4:1}" ;;
esac
""")
            for name in ("systemd-analyze", "test-python", "niri"):
                (programs / name).write_text("#!/bin/sh\n")
            # Without a user bus, the gate asks for one again after each pause.
            for name, body in ({"sleep": ""} | (commands or {})).items():
                (programs / name).write_text(f"#!/bin/sh\n{body}\n")
            for script in programs.iterdir():
                script.chmod(0o755)
            reached = programs / "reached"
            environment = os.environ | {
                "PATH": f"{programs}:{path or os.environ['PATH']}",
                "FAILS": fails,
                "HANGS": hangs,
                "LEAVES_OUT": leaves_out,
                "REACHED": str(reached),
                "WORKSPACE_TESTS": "running 3 tests\n" + "".join(
                    f"test {name} ... ignored{reason}\n" for name, reason in ignored
                ) + "test ran ... ok\n",
                "WORKSPACE_STATUS": str(workspace_status),
                "WALDO_GATE_PYTHON": str(programs / "test-python"),
                "WALDO_GATE_REQUIRE_PRIVATE_DESKTOPS": "0",
                "WALDO_GATE_REQUIRE_FIXTURE_WINDOWS": "0",
                "NIRI_SOCKET": "fake-niri",
                "WAYLAND_DISPLAY": "fake-wayland",
                "XDG_RUNTIME_DIR": directory,
            } | variables
            environment.pop("WALDO_GATE_SESSION_DIRECTORY", None)
            # Files, since nobody reads while the test waits for the gate to
            # end, and a pipe can hold less than the gate's summary.
            output, errors = programs / "stdout", programs / "stderr"
            with output.open("w") as stdout, errors.open("w") as stderr:
                gate = subprocess.Popen(
                    [str(REPO / "scripts/gate"), *args], env=environment,
                    stdout=stdout, stderr=stderr,
                )
            if hangs:
                while not reached.exists() and gate.poll() is None:
                    time.sleep(0.02)
                gate.send_signal(signal.SIGTERM)
                gate.wait(timeout=30)
                reached.unlink()
            gate.wait(timeout=60)
            result = subprocess.CompletedProcess(
                gate.args, gate.returncode, output.read_text(), errors.read_text())
            return result, result.stdout.split("Test omissions:")[1]


class GateAccountTests(GateRunner):
    """A full run, on a machine with none of the desktop prerequisites."""

    def assert_not_run(self, summary, names, reason):
        """Assert that the summary names exactly `names` as not run."""
        lines = [line for line in summary.splitlines() if "(not run: " in line]
        self.assertEqual(lines, [f"Omitted {name} (not run: {reason})" for name in names])
        self.assertNotIn("No test omissions recorded", summary)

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
                    f"Omitted module::tests::lost (not in scripts/gate; ignored by Cargo: {named})",
                    summary,
                )

    def test_a_second_ignored_test_of_a_name_the_gate_runs_is_not_taken_for_it(self):
        result, summary = self.run_gate([(LISTED, ""), (LISTED, ", another crate's")])
        self.assertEqual(result.returncode, 1)
        self.assertEqual(summary.count(f"Omitted {LISTED} "), 1)

    def test_an_unlisted_test_is_named_beside_another_failure(self):
        result, summary = self.run_gate([("module::tests::lost", "")], "--all", fails="clippy")
        self.assertIn(
            "Gate failed at: clippy (warnings denied) every ignored test accounted for",
            result.stderr,
        )
        self.assertIn("Omitted module::tests::lost (not in scripts/gate", summary)

    def test_a_run_stopped_before_its_tests_names_them_all(self):
        for fails, stage in (("fmt", "cargo fmt --check"), ("check", "cargo check"),
                             ("clippy", "clippy (warnings denied)")):
            with self.subTest(stage=stage):
                result, summary = self.run_gate([], fails=fails)
                self.assertEqual(result.returncode, 1)
                self.assertIn(f"Gate failed at: {stage}\n", result.stderr)
                self.assertNotIn("==> cargo test", result.stdout)
                self.assert_not_run(
                    summary, [WORKSPACE, *FIXTURES, *PRIVATE, *LIVE, PYTHON],
                    f"the gate stopped at the failure of {stage}",
                )

    def test_a_run_stopped_at_the_workspace_suite_names_the_tests_after_it(self):
        result, summary = self.run_gate([(LISTED, "")], workspace_status=1)
        self.assertEqual(result.returncode, 1)
        self.assertIn("Gate failed at: cargo test\n", result.stderr)
        self.assert_not_run(
            summary, [*FIXTURES, *PRIVATE, *LIVE, PYTHON],
            "the gate stopped at the failure of cargo test",
        )

    def test_a_workspace_suite_that_does_not_build_is_named(self):
        _, summary = self.run_gate([], "--all", fails="--workspace --no-fail-fast")
        self.assert_not_run(summary, [WORKSPACE], "it did not build")

    def test_a_part_of_the_gate_stopped_by_a_failure_names_the_tests_after_it(self):
        for mode, tests in (("--private-desktops", PRIVATE), ("--session-tests", [*LIVE, PYTHON])):
            with self.subTest(mode=mode):
                result, summary = self.run_gate([], mode, fails=tests[0])
                self.assertEqual(result.returncode, 1)
                self.assert_not_run(
                    summary, tests[1:], f"the gate stopped at the failure of {tests[0]}")

    def test_a_failed_prerequisite_check_names_the_tests_it_was_for(self):
        with tempfile.TemporaryDirectory() as runtime, \
                socket.socket(socket.AF_UNIX) as bus:
            bus.bind(f"{runtime}/bus")
            for args in ([], ["--all"]):
                with self.subTest(args=args):
                    result, summary = self.run_gate(
                        [], "--private-desktops", *args, XDG_RUNTIME_DIR=runtime)
                    self.assertIn("Gate failed at: private desktop tests\n", result.stderr)
                    self.assert_not_run(
                        summary, PRIVATE, "a check for the private desktop prerequisites failed")

    def test_the_user_manager_is_asked_for_again_before_it_is_called_missing(self):
        # The bus answers from the first call. The manager takes its name on
        # it just before the third, or never.
        for ready_at, missing in ((3, False), (1000, True)):
            with self.subTest(ready_at=ready_at), \
                    tempfile.TemporaryDirectory() as runtime, \
                    socket.socket(socket.AF_UNIX) as bus:
                bus.bind(f"{runtime}/bus")
                calls = Path(runtime, "calls")
                _, summary = self.run_gate(
                    [], "--private-desktops", "--all", XDG_RUNTIME_DIR=runtime,
                    commands={"busctl": f"""
[ "$1" = --user ] || {{ echo 'as 1 "org.a11y.Bus"'; exit; }}
echo >>{calls}
[ "$(wc -l <{calls})" -lt {ready_at} ] || echo 'as 1 "org.freedesktop.systemd1"'
"""})
                self.assertEqual("systemd user manager unavailable" in summary, missing, summary)
                self.assertGreaterEqual(len(calls.read_text().splitlines()), 3)

    def test_an_interrupted_run_names_the_tests_it_did_not_finish(self):
        result, summary = self.run_gate([], hangs="--workspace --no-fail-fast")
        self.assertNotEqual(result.returncode, 0)
        self.assert_not_run(
            summary, [WORKSPACE, *FIXTURES, *PRIVATE, *LIVE, PYTHON], "the gate was interrupted")


# What scripts/gate itself runs to reach the private desktop tests.
GATE_TOOLS = ("awk", "bash", "cat", "dirname", "env", "grep", "id", "mktemp",
              "rm", "sed", "tee", "timeout", "touch")

# Stand-ins for the programs the private desktop tests need beside Niri, each
# answering the gate's questions as on a machine that has everything.
PRIVATE_PROGRAMS = {
    **dict.fromkeys(("Xvfb", "Xwayland", "chromium", "firefox", "gnome-keyring-daemon",
                     "python3", "systemctl", "systemd-run", "wl-paste",
                     "xwayland-satellite"), ""),
    "busctl": """echo 'as 2 "org.freedesktop.systemd1" "org.a11y.Bus"'""",
    # The gate ends the bus it started by its process.
    "dbus-daemon": f"""{shutil.which("sleep")} 60 </dev/null >/dev/null 2>&1 &
echo unix:path=/nowhere
echo $!""",
}


@unittest.skipUnless(Path("/sys/fs/cgroup/cgroup.controllers").is_file(),
                     "no cgroup v2 hierarchy, which the private desktop tests need")
class GatePrivateDesktopTests(GateRunner):
    """The private desktop stage, on a machine with every prerequisite or with
    one of them gone, whatever the machine these tests run on has."""

    # A program, and a test that cannot run without it.
    NEEDED = {
        "Xvfb": "failed_start_removes_its_runtime_directory",
        "systemd-run": "runtime::tests::a_dead_or_stalled_supervisor_leaves_no_scope_or_runtime_directory",
        "dbus-daemon": "runtime::tests::the_accessibility_check_answers_either_way_and_leaves_nothing_behind",
        "python3": "a_held_pointer_moves_and_is_released_in_the_application",
        "xwayland-satellite": "x11_launch_opens_a_window_only_on_its_private_desktop",
        "chromium": "a_chromium_page_is_read_and_worked_beside_the_focused_window",
        "firefox": "a_firefox_page_is_read_and_worked_beside_the_focused_window",
        "gnome-keyring-daemon": "a_program_can_keep_a_password_without_anybody_being_asked",
        "wl-paste": "a_clipboard_reader_that_stops_reading_holds_neither_the_paste_nor_the_stop",
    }

    def run_stage(self, required, without=None, leaves_out=""):
        with tempfile.TemporaryDirectory() as directory, \
                socket.socket(socket.AF_UNIX) as bus:
            bus.bind(f"{directory}/bus")
            tools = Path(directory, "tools")
            tools.mkdir()
            for name in GATE_TOOLS:
                (tools / name).symlink_to(shutil.which(name))
            commands = {name: body for name, body in PRIVATE_PROGRAMS.items() if name != without}
            return self.run_gate(
                [], "--private-desktops", "--all", commands=commands, path=tools,
                leaves_out=leaves_out, XDG_RUNTIME_DIR=directory,
                WALDO_GATE_REQUIRE_PRIVATE_DESKTOPS="1" if required else "0")

    def test_a_strict_run_with_every_prerequisite_runs_every_test(self):
        result, summary = self.run_stage(required=True)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        # Without an NVIDIA card, one test that ran is named as run in part.
        self.assertNotIn("Omitted ", summary)
        for name in PRIVATE:
            self.assertIn(f"test {name} ... ok", result.stdout)

    def test_a_strict_run_fails_at_each_test_whose_prerequisite_is_missing(self):
        for program, name in self.NEEDED.items():
            with self.subTest(program=program):
                self.assertIn(name, PRIVATE)
                result, summary = self.run_stage(required=True, without=program)
                self.assertEqual(result.returncode, 1)
                failed = result.stderr.split("Gate failed at: ")[1].split()
                self.assertIn(name, failed)
                self.assert_omitted(summary, name, program)
                self.assertNotIn(f"test {name} ... ok", result.stdout)

    def test_a_run_that_is_not_strict_names_the_test_it_leaves_out_and_passes(self):
        result, summary = self.run_stage(required=False, without="wl-paste")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assert_omitted(summary, self.NEEDED["wl-paste"], "wl-paste")

    def test_a_browser_that_a_test_left_out_is_named_with_why(self):
        name = "browsers_show_their_page_by_their_plain_command_with_nothing_over_it"
        self.assertIn(name, PRIVATE)
        result, summary = self.run_stage(required=True, leaves_out=name)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(
            [line for line in summary.splitlines() if line.startswith("Omitted ")],
            [f"Omitted chromium from {name} (no sandbox here)",
             f"Omitted electron40 from {name} (no display)"])

    def assert_omitted(self, summary, name, program):
        reason = ("no Chromium browser on PATH" if program == "chromium"
                  else f"missing on PATH: {program}")
        self.assertIn(f"Omitted {name} ({reason})", summary)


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
            environment.pop("WALDO_GATE_SESSION_DIRECTORY", None)
            gate = REPO / "scripts/gate"
            if python_fixture is not None:
                fixture_root = commands / "fixture"
                suite = fixture_root / "scripts/tests"
                suite.mkdir(parents=True)
                gate = Path(shutil.copy2(gate, suite.parent / "gate"))
                shutil.copy2(REPO / "scripts/run-python-tests.py", suite.parent)
                (suite / "test_sample.py").write_text(python_fixture)
                environment["WALDO_GATE_PYTHON"] = sys.executable
            return subprocess.run(
                [str(gate), "--session-tests", *args],
                env=environment, capture_output=True, text=True, timeout=60,
            )

    def test_all_reports_session_start_failure_and_runs_python(self):
        result = self.run_gate("--all", python_status=1)
        self.assertEqual(result.returncode, 1)
        self.assertIn("Could not start the test desktop", result.stderr)
        self.assertIn("Python suite (Niri=, Wayland=)", result.stdout)
        self.assertIn("Gate failed at: disposable Niri session Python launcher tests", result.stderr)
        for name in LIVE:
            self.assertIn(
                f"Omitted {name} (not run: the disposable Niri session ended first)", result.stdout)

    def test_fail_fast_stops_at_session_start_failure(self):
        result = self.run_gate()
        self.assertEqual(result.returncode, 1)
        self.assertIn("Gate failed at: disposable Niri session", result.stderr)
        self.assertNotIn("Python suite", result.stdout)
        for name in (*LIVE, PYTHON):
            self.assertIn(
                f"Omitted {name} (not run: the gate stopped at the failure of disposable Niri session)",
                result.stdout,
            )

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

    def test_a_python_suite_cut_short_names_what_it_skipped_and_did_not_finish(self):
        result = self.run_gate(
            "--all",
            start_session=True,
            python_fixture="""import os
from pathlib import Path
import signal
import time
import unittest

SUITE = os.getpid()  # Each test runs in a process this one starts.

class Sample(unittest.TestCase):
    @unittest.skip("fixture unavailable")
    def test_a_skipped(self):
        pass

    def test_b_ends_the_suite(self):
        omissions = Path(os.environ["TMPDIR"], "test-omissions")
        deadline = time.monotonic() + 30
        while "test_a_skipped" not in omissions.read_text() and time.monotonic() < deadline:
            time.sleep(0.01)
        os.kill(SUITE, signal.SIGKILL)

    def test_c_unfinished(self):
        while os.getppid() == SUITE:
            time.sleep(0.01)
""",
        )
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout.count("Test omissions:"), 1)
        summary = result.stdout.split("Test omissions:")[1]
        self.assertIn("Omitted test_sample.Sample.test_a_skipped (fixture unavailable)", summary)
        for name in ("test_b_ends_the_suite", "test_c_unfinished"):
            self.assertIn(
                f"Omitted test_sample.Sample.{name} (not finished: the Python suite ended first)",
                summary,
            )
        self.assertNotIn("(not run: the disposable", summary)
        self.assertIn("Omitted accessibility_backend_connects_to_the_live_session_bus", summary)

    def test_a_python_test_that_ends_its_process_fails_and_the_rest_still_run(self):
        result = self.run_gate(
            "--all",
            start_session=True,
            python_fixture="""import os
import unittest

class Sample(unittest.TestCase):
    def test_a_ends_its_process(self):
        os._exit(3)

    def test_b_after(self):
        pass
""",
        )
        self.assertEqual(result.returncode, 1)
        self.assertIn("Gate failed at: Python launcher tests", result.stderr)
        self.assertIn("its process ended with exit status 3", result.stdout)
        self.assertIn("test_sample.Sample.test_b_after ... ok", result.stdout)
        self.assertIn("Ran 2 of 2 tests", result.stdout)
        self.assertNotIn("test_sample", result.stdout.split("Test omissions:")[1])


if __name__ == "__main__":
    unittest.main()
