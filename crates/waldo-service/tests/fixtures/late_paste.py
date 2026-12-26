"""A password field that comes to its paste late, as a busy application does.

It keeps a clipboard history of its own: it reads each new clipboard a while
after it hears of it, which is after the paste chord and before the paste, and
adds what it read as a line to the file `history` beside the record.

The first path keeps what the field holds. The second number is how many
milliseconds pass between Control+V and the field asking for the clipboard.
Each Control+V adds a line to the file `asked` beside the record.
"""

from pathlib import Path
import sys

import gi

gi.require_version("Gtk", "4.0")
gi.require_version("Gdk", "4.0")
from gi.repository import Gdk, GLib, Gtk


record = Path(sys.argv[1])
delay = int(sys.argv[2])


def activate(app):
    window = Gtk.ApplicationWindow(application=app, title="Waldo late paste probe")
    window.set_default_size(320, 120)
    entry = Gtk.PasswordEntry()
    window.set_child(entry)

    def paste():
        entry.get_delegate().emit("paste-clipboard")
        return GLib.SOURCE_REMOVE

    def key_pressed(_controller, key, _keycode, modifiers):
        if key == Gdk.KEY_v and modifiers & Gdk.ModifierType.CONTROL_MASK:
            with record.with_name("asked").open("a") as asked:
                asked.write("ctrl+v\n")
            GLib.timeout_add(delay, paste)
            return True
        return False

    clipboard = window.get_display().get_clipboard()

    def remember(clipboard, result):
        try:
            text = clipboard.read_text_finish(result)
        except GLib.Error:
            return  # replaced as it was read, or no text
        with record.with_name("history").open("a") as history:
            history.write(f"{text}\n")

    def changed(clipboard):
        def read():
            clipboard.read_text_async(None, remember)
            return GLib.SOURCE_REMOVE

        GLib.timeout_add(350, read)

    clipboard.connect("changed", changed)
    keys = Gtk.EventControllerKey()
    keys.set_propagation_phase(Gtk.PropagationPhase.CAPTURE)
    keys.connect("key-pressed", key_pressed)
    entry.add_controller(keys)
    entry.connect("changed", lambda entry: record.write_text(entry.get_text()))
    window.connect("notify::is-active", lambda *_: record.touch())
    window.present()
    entry.grab_focus()


app = Gtk.Application(application_id="org.example.WaldoLatePasteProbe")
app.connect("activate", activate)
app.run([])
