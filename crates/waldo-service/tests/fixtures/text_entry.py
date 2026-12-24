"""Two labelled fields and a key sink, recording what each holds or was typed.

Field A has focus when the window opens. Every change rewrites the record,
a JSON object at the path given, so a test reads where text arrived. "drawn"
is the text of field A in the last frame handed to the compositor, which can
trail "a" for as long as the machine is busy. The caret of the field with
the focus blinks for ten minutes after the last input.
"""

import json
from pathlib import Path
import sys

import gi

gi.require_version("Gtk", "4.0")
gi.require_version("Gdk", "4.0")
from gi.repository import Gdk, Gio, GLib, Gtk


record = Path(sys.argv[1])
state = {"a": "alpha", "b": "", "activated": "", "typed": "", "drawn": ""}


def save():
    record.write_text(json.dumps(state))


def labelled(widget, label):
    widget.update_property([Gtk.AccessibleProperty.LABEL], [label])
    return widget


def record_drawn(text):
    state["drawn"] = text
    save()
    return GLib.SOURCE_REMOVE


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
    for key, entry in (("a", first), ("b", second)):

        def changed(entry, key=key):
            state[key] = entry.get_text()
            save()

        entry.connect("changed", changed)

    def activated(entry):
        state["activated"] = entry.get_text()
        save()

    second.connect("activate", activated)

    sink = labelled(Gtk.DrawingArea(), "Waldo key sink")
    sink.set_content_height(60)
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

    for widget in (first, second, sink):
        column.append(widget)
    window.set_child(column)
    window.present()

    def painted(_clock):
        text = first.get_text()
        if text != state["drawn"]:
            # Once idle, the main loop has sent the painted frame.
            GLib.idle_add(record_drawn, text, priority=GLib.PRIORITY_LOW)

    window.get_frame_clock().connect("after-paint", painted)
    first.grab_focus()
    save()


# Each process opens its own window, so a test can run two side by side.
app = Gtk.Application(
    application_id="org.example.WaldoTextEntryProbe",
    flags=Gio.ApplicationFlags.NON_UNIQUE,
)
app.connect("activate", activate)
app.run([])
