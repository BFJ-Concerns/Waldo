"""Two labelled fields, a key sink and a button, recording what reached each.

Field A has focus when the window opens. Every change rewrites the record,
a JSON object at the path given, so a test reads where text arrived. A frame
on the screen can trail the record for as long as the machine is busy, so the
key sink is filled with blue and with red at ten times the length of field A's
text, drawn in the same frame as that text. The caret of the field with the
focus blinks for ten minutes after the last input.

Given a second path, the window is made ready and opens once a file is there,
so a test chooses the moment.
"""

import json
from pathlib import Path
import sys

import gi

gi.require_version("Gtk", "4.0")
gi.require_version("Gdk", "4.0")
from gi.repository import Gdk, Gio, GLib, Gtk


record = Path(sys.argv[1])
open_at = Path(sys.argv[2]) if len(sys.argv) > 2 else None
state = {"a": "alpha", "b": "", "b_selection": [0, 0], "activated": "", "typed": "", "pressed": 0}


def save():
    record.write_text(json.dumps(state))


def labelled(widget, label):
    widget.update_property([Gtk.AccessibleProperty.LABEL], [label])
    return widget


def activate(app):
    # The default is ten seconds, which a slow test outlasts. GTK counts the
    # time in microseconds in 32 bits, so an hour overflows it.
    Gtk.Settings.get_default().set_property("gtk-cursor-blink-timeout", 600)
    window = Gtk.ApplicationWindow(application=app, title="Waldo text entry probe")
    window.set_default_size(420, 320)
    column = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=24)
    column.set_margin_top(24)
    column.set_margin_start(24)
    column.set_margin_end(24)

    first = labelled(Gtk.Entry(text=state["a"]), "Waldo field A")
    second = labelled(Gtk.Entry(), "Waldo field B")
    sink = labelled(Gtk.DrawingArea(), "Waldo key sink")
    sink.set_content_height(60)

    sink.set_name("sink")
    style = Gtk.CssProvider()
    Gtk.StyleContext.add_provider_for_display(
        window.get_display(), style, Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION
    )

    def fill_sink():
        red = min(10 * len(first.get_text()), 255)
        style.load_from_data(f"#sink {{ background: rgb({red}, 0, 200); }}".encode())

    fill_sink()
    for key, entry in (("a", first), ("b", second)):

        def changed(entry, key=key):
            state[key] = entry.get_text()
            fill_sink()
            save()

        entry.connect("changed", changed)

    # The two ends of field B's selection, both at the caret when it is empty.
    def selection_changed(*_):
        bounds = second.get_selection_bounds()
        caret = second.get_position()
        state["b_selection"] = list(bounds) if bounds else [caret, caret]
        save()

    second.connect("notify::cursor-position", selection_changed)
    second.connect("notify::selection-bound", selection_changed)

    def activated(entry):
        state["activated"] = entry.get_text()
        save()

    second.connect("activate", activated)

    sink.set_focusable(True)
    click = Gtk.GestureClick()
    click.connect("pressed", lambda *_: sink.grab_focus())
    sink.add_controller(click)
    keys = Gtk.EventControllerKey()

    def key_pressed(_controller, keyval, _keycode, _modifiers):
        if keyval in (Gdk.KEY_Tab, Gdk.KEY_ISO_Left_Tab):
            return False  # focus moves on from the sink as from any widget
        code = Gdk.keyval_to_unicode(keyval)
        if code:
            state["typed"] += chr(code)
            save()
        return True

    keys.connect("key-pressed", key_pressed)
    sink.add_controller(keys)

    # Last in the column, so the fields and the sink keep their places and the
    # order in which Tab reaches them.
    button = Gtk.Button(label="Waldo button")

    def pressed(_button):
        state["pressed"] += 1
        save()

    button.connect("clicked", pressed)

    for widget in (first, second, sink, button):
        column.append(widget)
    window.set_child(column)

    def open_window():
        if open_at and not open_at.exists():
            return GLib.SOURCE_CONTINUE
        window.present()
        first.grab_focus()
        save()
        return GLib.SOURCE_REMOVE

    if open_window() == GLib.SOURCE_CONTINUE:
        record.with_suffix(".ready").touch()
        GLib.timeout_add(5, open_window)


# Each process opens its own window, so a test can run two side by side.
app = Gtk.Application(
    application_id="org.example.WaldoTextEntryProbe",
    flags=Gio.ApplicationFlags.NON_UNIQUE,
)
app.connect("activate", activate)
app.run([])
