"""Offer a single known representation on the test's Wayland clipboard."""

from pathlib import Path
import sys

import gi

gi.require_version("Gtk", "4.0")
gi.require_version("Gdk", "4.0")
from gi.repository import Gdk, GLib, Gtk

Gtk.init()
display = Gdk.Display.get_default()
clipboard = display.get_clipboard()
provider = Gdk.ContentProvider.new_for_bytes(sys.argv[2], GLib.Bytes.new(sys.argv[3].encode()))
window = Gtk.Window(title="Waldo clipboard snapshot")


def offer_when_focused(window, _property):
    if window.is_active():
        if not clipboard.set_content(provider):
            raise RuntimeError("GTK refused the test clipboard provider")
        display.sync()
        Path(sys.argv[1]).touch()


window.connect("notify::is-active", offer_when_focused)
window.present()
GLib.MainLoop().run()
