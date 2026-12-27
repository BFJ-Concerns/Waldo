"""Exercise the fixture's real GTK widgets on an isolated X display."""

from pathlib import Path
import sys
import unittest

# The files beside this one, however unittest was given it.
sys.path.insert(0, str(Path(__file__).resolve().parent))
from fixture_window import require_fixture_window, run_in_window

FIXTURES = Path(__file__).resolve().parents[2] / "crates/waldo-verification/fixtures"


class WideFormTest(unittest.TestCase):
    def test_reviews_can_only_be_submitted_while_wide(self):
        require_fixture_window(self)
        result = run_in_window(
            Path(__file__).resolve(), "--gtk-check", accessibility="none", timeout=90)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)


def gtk_check():
    import hashlib
    import io
    import json
    import time

    sys.path.insert(0, str(FIXTURES))
    from wide_form import Gio, Gtk, WideForm
    from gi.repository import GLib

    check = unittest.TestCase()
    record = io.StringIO()
    app = Gtk.Application(flags=Gio.ApplicationFlags.NON_UNIQUE)
    app.register()
    window = WideForm(app, minimum_width=800, record=record)
    window.present()

    def at_width(expected):
        context = GLib.MainContext.default()
        deadline = time.monotonic() + 30
        while window.width != expected and time.monotonic() < deadline:
            context.iteration(False)
            time.sleep(0.005)
        check.assertEqual(window.width, expected)

    try:
        at_width(420)
        check.assertFalse(window.entry.get_sensitive())
        check.assertFalse(window.submit.get_sensitive())

        window.set_default_size(800, 260)
        at_width(800)
        check.assertTrue(window.entry.get_sensitive())
        check.assertTrue(window.submit.get_sensitive())
        window.submit.emit("clicked")  # An empty code does not complete the task.
        window.entry.set_text("WIDE-42")

        window.set_default_size(799, 260)
        at_width(799)
        check.assertFalse(window.entry.get_sensitive())
        check.assertFalse(window.submit.get_sensitive())
        window.submit.emit("clicked")  # A direct activation must also be refused.

        window.set_default_size(800, 260)
        at_width(800)
        window.submit.emit("clicked")
        check.assertEqual(window.result.get_label(), "Review submitted")
        events = [json.loads(line) for line in record.getvalue().splitlines()]
        first_width = events.index({"event": "width", "width": 420,
                                    "minimum_width": 800, "form_enabled": False})
        check.assertEqual(
            [(event["event"], event["width"]) for event in events[first_width:]],
            [("width", 420), ("width", 800), ("entry_changed", 800),
             ("width", 799), ("width", 800), ("submitted", 800)],
        )
        check.assertEqual(events[-1]["code_sha256"], hashlib.sha256(b"WIDE-42").hexdigest())
    finally:
        window.destroy()


if __name__ == "__main__":
    if sys.argv[1:] == ["--gtk-check"]:
        gtk_check()
    else:
        unittest.main()
