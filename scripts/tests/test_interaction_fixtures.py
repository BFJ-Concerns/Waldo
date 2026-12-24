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


# Clicks a grid that has no window, and compares the colours it would paint.
GRID = """
import sys
from types import SimpleNamespace
sys.path.insert(0, sys.argv[1])
sys.dont_write_bytecode = True
import coordinate_grid
from unittest import mock

def colours(scenario):
    options = SimpleNamespace(scenario=scenario, seed=7, columns=5, rows=3, delay_ms=750,
                              continuous_hz=20)
    grid = coordinate_grid.CoordinateFixture.__new__(coordinate_grid.CoordinateFixture)
    vars(grid).update(options=options, phase=0, click_count=0, interceptor_count=0,
                      frame_count=0, continuous_source=None, area=mock.Mock(),
                      record_pointer_event=mock.Mock())
    shown = lambda: [grid.colour(column, row) for row in range(3) for column in range(5)]
    before = shown()
    with mock.patch.object(coordinate_grid, "GLib") as glib:
        grid.pointer_event(None, 1, 0, 0, "release")
        clicked = shown()
        if scenario == "delayed":
            (delay, change), _ = glib.timeout_add.call_args
            assert delay == 750
            change()
    return before, clicked, shown()

before, clicked, changed = colours("delayed")
assert clicked == before, "the click itself was shown"
assert changed[0] != before[0] and changed[1:] == before[1:]
before, clicked, _ = colours("interception")
assert clicked[1] != before[1], "a click that reached the grid was not shown"
"""


class DelayedGrid(unittest.TestCase):
    def test_the_first_thing_a_delayed_grid_shows_is_the_delayed_change(self):
        with tempfile.TemporaryDirectory() as directory:
            package = Path(directory, "gi")
            package.mkdir()
            (package / "__init__.py").write_text(GI.format(missing=False))
            (package / "repository.py").write_text(REPOSITORY)
            result = subprocess.run(
                [sys.executable, "-c", GRID, str(FIXTURES)],
                env={"PYTHONPATH": directory, "PYTHONDONTWRITEBYTECODE": "1"},
                capture_output=True, text=True, timeout=20)
        self.assertEqual(result.returncode, 0, result.stderr)


if __name__ == "__main__":
    unittest.main()
