"""An editable field and a clipboard watcher that reads before the field pastes."""

from pathlib import Path
import sys

import gi

gi.require_version("Gtk", "4.0")
gi.require_version("Gdk", "4.0")
from gi.repository import Gdk, Gio, GLib, Gtk


log = Path(sys.argv[1])
original = "before café after"


def activate(app):
    window = Gtk.ApplicationWindow(application=app, title="Waldo paste probe")
    entry = Gtk.Entry(text=original)
    window.set_child(entry)
    clipboard = window.get_display().get_clipboard()
    requested = False
    watched = False

    def paste_when_watched():
        nonlocal requested
        if requested and watched and not log.with_suffix(".block").exists():
            requested = False
            entry.get_delegate().emit("paste-clipboard")

    def save_read(clipboard, result):
        nonlocal watched
        try:
            text = clipboard.read_text_finish(result)
        except GLib.Error as error:
            if error.matches(Gio.io_error_quark(), Gio.IOErrorEnum.NOT_SUPPORTED):
                return
            raise
        if text and text.startswith("paste-"):
            watched = True
            log.with_suffix(".watched").write_text(text)
            paste_when_watched()

    def changed(clipboard):
        clipboard.read_text_async(None, save_read)

    def key_pressed(_controller, key, _keycode, modifiers):
        nonlocal requested
        if key == Gdk.KEY_v and modifiers & Gdk.ModifierType.CONTROL_MASK:
            requested = True
            paste_when_watched()
            return True
        return False

    keys = Gtk.EventControllerKey()
    keys.set_propagation_phase(Gtk.PropagationPhase.CAPTURE)
    keys.connect("key-pressed", key_pressed)
    entry.add_controller(keys)
    entry.connect("changed", lambda entry: log.write_text(entry.get_text()))
    clipboard.connect("changed", changed)
    window.present()
    entry.grab_focus()
    entry.select_region(7, 11)
    log.write_text(original)


app = Gtk.Application(application_id="org.example.WaldoPasteProbe")
app.connect("activate", activate)
app.run([])
