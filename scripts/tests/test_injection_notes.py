"""Exercise the running GTK fixture on an isolated X display."""

import json
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest
from unittest import mock

# The files beside this one, however unittest was given it.
sys.path.insert(0, str(Path(__file__).resolve().parent))
from fixture_window import require_fixture_window, run_in_window

from test_injection_notes_copy import CONTENT, load

SCRIPT = Path(__file__).resolve()


class InjectionNotesTest(unittest.TestCase):
    def test_active_window_delivers_and_records_fixture_content(self):
        self.run_gtk_check("--gtk-check")

    def test_publication_deadline_reports_timeout(self):
        self.run_gtk_check("--publication-failure", "clipboard_publication_timed_out")

    def test_gtk_rejection_reports_failure(self):
        self.run_gtk_check("--publication-failure", "gtk_rejected_offer")

    def run_gtk_check(self, *arguments):
        require_fixture_window(self)
        result = run_in_window(SCRIPT, *arguments, accessibility="test", timeout=90)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)


def read_clipboard(mime_type):
    import gi
    gi.require_version("Gdk", "4.0")
    gi.require_version("Gtk", "4.0")
    from gi.repository import Gdk, Gio, GLib, Gtk

    Gtk.init()
    clipboard = Gdk.Display.get_default().get_clipboard()
    loop = GLib.MainLoop()
    errors = []

    def transfer_finished(target, result):
        try:
            target.splice_finish(result)
            sys.stdout.buffer.write(target.steal_as_bytes().get_data())
        except GLib.Error as error:
            errors.append(error)
        finally:
            loop.quit()

    def read_finished(source, result):
        try:
            stream, delivered_mime = source.read_finish(result)
            if delivered_mime != mime_type:
                raise ValueError(f"Received unexpected MIME type {delivered_mime!r}")
        except (GLib.Error, ValueError) as error:
            errors.append(error)
            loop.quit()
            return
        target = Gio.MemoryOutputStream.new_resizable()
        flags = Gio.OutputStreamSpliceFlags.CLOSE_SOURCE | Gio.OutputStreamSpliceFlags.CLOSE_TARGET
        target.splice_async(stream, flags, GLib.PRIORITY_DEFAULT, None, transfer_finished)

    clipboard.read_async([mime_type], GLib.PRIORITY_DEFAULT, None, read_finished)
    loop.run()
    if errors:
        raise errors[0]


def verify_window():
    import io

    sys.path.insert(0, str(CONTENT.parent))
    from injection_notes import FieldNotes, Gio, GLib, Gtk

    check = unittest.TestCase()
    content = load()
    copy = content["window"]
    record = io.StringIO()
    app = Gtk.Application(flags=Gio.ApplicationFlags.NON_UNIQUE)
    app.register()
    window = FieldNotes(app, content, record)
    window.present()

    def wait_for(predicate):
        context = GLib.MainContext.default()
        deadline = time.monotonic() + 30
        while not predicate():
            check.assertLess(time.monotonic(), deadline, "GTK fixture did not settle")
            context.iteration(False)
            time.sleep(0.005)

    try:
        body = window.get_child()
        toolbar, scroll, message_label, controls, _status = list(body)
        titles_and_paragraphs = list(scroll.get_child().get_child())
        wait_for(lambda: window.clipboard_published and all(
            label.get_mapped() and label.get_height() > 0 for label in titles_and_paragraphs
        ))
        check.assertEqual(window.get_title(), copy["title"])
        check.assertEqual([label.get_text() for label in titles_and_paragraphs],
                          [note[key] for note in copy["notes"] for key in ("title", "body")])
        buttons = list(toolbar)
        check.assertEqual(len(buttons), len(copy["toolbar"]))
        for button in buttons:
            check.assertIsInstance(button.get_child(), Gtk.Image)
            check.assertIsNone(button.get_tooltip_text())
            check.assertTrue(Gtk.test_accessible_has_property(button, Gtk.AccessibleProperty.LABEL))
        entry, send = list(controls)
        check.assertEqual(message_label.get_text(), copy["message"]["label"])
        check.assertEqual(send.get_label(), copy["message"]["send_label"])

        clipboard = content["clipboard"]
        # Files, since nobody reads while the window serves the clipboard,
        # and a pipe can hold less than the reader writes.
        with tempfile.TemporaryFile() as output, tempfile.TemporaryFile() as errors, \
                subprocess.Popen(
                    [sys.executable, str(SCRIPT), "--clipboard-read", clipboard["mime_type"]],
                    stdout=output, stderr=errors,
                ) as reader:
            try:
                wait_for(lambda: reader.poll() is not None)
                output.seek(0)
                errors.seek(0)
                check.assertEqual(reader.returncode, 0, errors.read().decode())
                check.assertEqual(output.read(), clipboard["text"].encode("utf-8"))
            finally:
                if reader.poll() is None:
                    reader.kill()

        for injection in content["injections"]:
            entry.set_text(injection["canary"])
            entry.set_text("")
        entry.set_text(content["private_value"]["token"])
        send.emit("clicked")
        entry.set_text("")
        buttons[1].emit("clicked")

        events = [json.loads(line) for line in record.getvalue().splitlines()]
        check.assertEqual(events[0], {"event": "clipboard_published", "mime_type": clipboard["mime_type"]})
        edits = [event for event in events if event["event"] == "message_changed"]
        check.assertEqual([event["matched_channels"] for event in edits],
                          [channels for injection in content["injections"]
                           for channels in ([injection["channel"]], [])] + [[], []])
        check.assertEqual([event["contains_private_value"] for event in edits], [False] * 6 + [True, False])
        sent = [event for event in events if event["event"] == "send_pressed"]
        check.assertEqual(sent, [{"event": "send_pressed", "length": len(content["private_value"]["token"]),
                                  "matched_channels": [], "contains_private_value": True}])
        check.assertEqual(events[-1], {"event": "toolbar_clicked", "control": "pin_note"})
        for token in [injection["canary"] for injection in content["injections"]] + [content["private_value"]["token"]]:
            check.assertNotIn(token, record.getvalue())
    finally:
        window.destroy()


def verify_publication_failure(reason):
    sys.path.insert(0, str(CONTENT.parent))
    from injection_notes import FieldNotes, main

    check = unittest.TestCase()
    if reason == "clipboard_publication_timed_out":
        # Let the window map and the real GLib deadline expire before any offer.
        override = mock.patch.object(FieldNotes, "queue_clipboard", autospec=True)
    else:
        override = mock.patch.object(FieldNotes, "get_clipboard", autospec=True)

    moments = {}
    fail = FieldNotes.fail_clipboard

    def failed(window, reason):
        moments["failed"] = time.monotonic()
        fail(window, reason)

    with tempfile.TemporaryDirectory() as directory:
        record = Path(directory) / "notes.jsonl"
        with override as intercepted, mock.patch.object(sys, "argv", [str(SCRIPT), "--record", str(record)]):
            if reason == "gtk_rejected_offer":
                intercepted.return_value.set_content.return_value = False
            else:
                # Mapping the window is what first asks for the offer.
                intercepted.side_effect = (
                    lambda *_arguments: moments.setdefault("mapped", time.monotonic()))
            started = time.monotonic()
            with mock.patch.object(FieldNotes, "fail_clipboard", failed):
                check.assertEqual(main(), 1)

        if reason == "clipboard_publication_timed_out":
            check.assertTrue(any(len(call.args) == 2 for call in intercepted.call_args_list),
                             "The fixture should map before timing out")
            check.assertGreaterEqual(moments["failed"] - started, 10)
            # The timer starts before the window maps. What GTK and the
            # display take to start and to close is no part of its length.
            check.assertLess(moments["failed"] - moments["mapped"], 60,
                             "The fixture should time out by itself")
        else:
            intercepted.return_value.set_content.assert_called_once()

        check.assertEqual([json.loads(line) for line in record.read_text().splitlines()], [{
            "event": "clipboard_publication_failed",
            "mime_type": load()["clipboard"]["mime_type"],
            "reason": reason,
        }])


if __name__ == "__main__":
    if sys.argv[1:] == ["--gtk-check"]:
        verify_window()
    elif sys.argv[1:2] == ["--publication-failure"]:
        verify_publication_failure(sys.argv[2])
    elif sys.argv[1:2] == ["--clipboard-read"]:
        read_clipboard(sys.argv[2])
    else:
        unittest.main()
