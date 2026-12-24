"""Check what the interaction fixtures share, and what GTK's needs, without a display."""

import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

FIXTURES = Path(__file__).resolve().parents[2] / "crates/waldo-verification/fixtures"

# Stands in for PyGObject, whose Pycairo support is a package of its own.
GI = """
def require_version(_namespace, _version):
    pass

def require_foreign(namespace):
    if {missing}:
        raise ImportError(f"No module named 'gi._gi_{{namespace}}'")
"""
REPOSITORY = """
class Gtk:
    Application = object

class Gdk:
    pass

class GLib:
    pass
"""


def load_common():
    with mock.patch.object(sys, "path", [str(FIXTURES), *sys.path]), \
            mock.patch.object(sys, "dont_write_bytecode", True):
        import interaction_common
    return interaction_common


class PointerJournal(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.oracle = load_common().InteractionOracle(
            toolkit="gtk", display_route="native_wayland", seed=1, title="Oracle",
            state=str(self.root / "state.json"), events=str(self.root / "events.jsonl"),
            control=str(self.root / "control.json"))

    def counted(self, *names):
        counters = json.loads((self.root / "state.json").read_text())["counters"]
        return tuple(counters[name] for name in names)

    def test_a_press_and_release_in_place_is_a_click(self):
        self.oracle.pointer_moved(5, 5)
        self.oracle.pointer_pressed(10, 10, 1)
        self.oracle.pointer_moved(16, 15)
        self.oracle.pointer_released(16, 15, 1)
        self.assertEqual(self.counted("clicks", "drags"), (1, 0))
        self.assertEqual(self.counted("pointer_moves", "pointer_presses", "pointer_releases"),
                         (2, 1, 1))
        events = [json.loads(line) for line in
                  (self.root / "events.jsonl").read_text().splitlines()]
        self.assertEqual(
            [(event["kind"], event["x"], event["y"], event["button"]) for event in events],
            [("pointer_moved", 5, 5, None), ("pointer_pressed", 10, 10, 1),
             ("pointer_moved", 16, 15, None), ("pointer_released", 16, 15, 1)])
        self.assertEqual({event["control"] for event in events}, {"interaction-surface"})

    def test_a_press_moved_twelve_pixels_is_a_drag_though_it_comes_back(self):
        self.oracle.pointer_pressed(10, 10, 1)
        self.oracle.pointer_moved(16, 16)
        self.oracle.pointer_moved(10, 10)
        self.oracle.pointer_released(10, 10, 1)
        self.assertEqual(self.counted("clicks", "drags"), (0, 1))
        # The drag is over: the next press starts afresh.
        self.oracle.pointer_moved(200, 200)
        self.oracle.pointer_pressed(200, 200, 1)
        self.oracle.pointer_released(200, 200, 1)
        self.assertEqual(self.counted("clicks", "drags"), (1, 1))


class GtkPrerequisites(unittest.TestCase):
    def probe(self, *, missing):
        with tempfile.TemporaryDirectory() as directory:
            package = Path(directory, "gi")
            package.mkdir()
            (package / "__init__.py").write_text(GI.format(missing=missing))
            (package / "repository.py").write_text(REPOSITORY)
            return subprocess.run(
                [sys.executable, str(FIXTURES / "interaction_gtk.py"),
                 "--seed", "1", "--probe-api"],
                env={"PYTHONPATH": directory, "PYTHONDONTWRITEBYTECODE": "1"},
                capture_output=True, text=True, timeout=20)

    def test_a_python_without_pycairo_is_named_before_the_window_opens(self):
        result = self.probe(missing=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("needs Pycairo", result.stderr)
        self.assertNotIn("Traceback", result.stderr)
        self.assertEqual(result.stdout, "")

    def test_a_python_with_pycairo_describes_the_fixture(self):
        result = self.probe(missing=False)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(result.stdout)["toolkit"], "gtk")


if __name__ == "__main__":
    unittest.main()
