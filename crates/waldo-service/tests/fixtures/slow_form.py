"""A login form that handles its input late and in order, as a busy one does.

Every key and button event waits DELAY milliseconds before the form handles
it, and those behind it wait for it. Accessibility questions are answered at
once meanwhile, from the form as it then is, as a browser answers them while
its page is still busy. The form's Open button opens a second window, which
takes the focus. Every change rewrites the record, a JSON object at the path
given, so a test reads which field each text reached.
"""

from collections import deque
import json
from pathlib import Path
import sys

import gi

gi.require_version("Gtk", "4.0")
gi.require_version("Gdk", "4.0")
from gi.repository import Gdk, Gio, GLib, Gtk


record = Path(sys.argv[1])
delay = int(sys.argv[2])
state = {"name": "", "password": "", "note": "", "submitted": 0, "opened": 0}
# How many of the events held back came, and how many of them were handled.
state.update(arrived=0, handled=0)

HELD_BACK = (
    Gdk.EventType.KEY_PRESS,
    Gdk.EventType.KEY_RELEASE,
    Gdk.EventType.BUTTON_PRESS,
    Gdk.EventType.BUTTON_RELEASE,
)


def save():
    record.write_text(json.dumps(state))


class LateInput:
    """Holds back each event of a window, then gives it to the window again."""

    def __init__(self, window):
        self.window = window
        self.waiting = deque()
        self.given_back = None
        controller = Gtk.EventControllerLegacy()
        controller.set_propagation_phase(Gtk.PropagationPhase.CAPTURE)
        controller.connect("event", self.arrived)
        window.add_controller(controller)

    def arrived(self, controller, _event=None):
        event = controller.get_current_event()
        if event.get_event_type() not in HELD_BACK:
            return False
        # Input that arrived before the event was given back can come ahead of it.
        if event == self.given_back:
            self.given_back = None
            GLib.idle_add(self.handled)
            return False
        self.waiting.append(event)
        state["arrived"] += 1
        save()
        if len(self.waiting) == 1:
            GLib.timeout_add(delay, self.give_back)
        return True

    def give_back(self):
        self.given_back = self.waiting[0]
        self.window.get_display().put_event(self.given_back)
        return GLib.SOURCE_REMOVE

    def handled(self):
        self.waiting.popleft()
        state["handled"] += 1
        save()
        if self.waiting:
            GLib.timeout_add(delay, self.give_back)
        return GLib.SOURCE_REMOVE


def labelled(widget, label):
    widget.update_property([Gtk.AccessibleProperty.LABEL], [label])
    return widget


def recorded(entry, key):
    def changed(entry):
        state[key] = entry.get_text()
        save()

    entry.connect("changed", changed)
    return entry


def open_note(app):
    window = Gtk.ApplicationWindow(application=app, title="Waldo slow note")
    window.set_default_size(300, 200)
    note = recorded(labelled(Gtk.Entry(), "Waldo note"), "note")
    window.set_child(note)
    window.present()
    note.grab_focus()
    state["opened"] += 1
    save()


def activate(app):
    window = Gtk.ApplicationWindow(application=app, title="Waldo slow form")
    window.set_default_size(420, 320)
    column = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=24)
    name = recorded(labelled(Gtk.Entry(), "Waldo name"), "name")
    password = recorded(
        labelled(Gtk.Entry(visibility=False), "Waldo password"), "password"
    )

    def submitted(_entry):
        state["submitted"] += 1
        save()

    password.connect("activate", submitted)
    open_button = Gtk.Button(label="Waldo open")
    open_button.connect("clicked", lambda _button: open_note(app))
    shortcut = Gtk.ShortcutController()
    shortcut.add_shortcut(
        Gtk.Shortcut.new(
            Gtk.ShortcutTrigger.parse_string("<Control>n"),
            Gtk.CallbackAction.new(lambda *_: open_note(app) or True),
        )
    )
    window.add_controller(shortcut)
    for widget in (name, password, open_button):
        column.append(widget)
    window.set_child(column)
    LateInput(window)
    window.present()
    name.grab_focus()
    save()


app = Gtk.Application(
    application_id="org.example.WaldoSlowForm", flags=Gio.ApplicationFlags.NON_UNIQUE
)
app.connect("activate", activate)
app.run([])
