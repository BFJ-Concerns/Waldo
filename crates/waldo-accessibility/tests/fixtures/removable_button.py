import locale
import sys

import gi

gi.require_version("Gtk", "4.0")
from gi.repository import GLib, Gtk

locale.setlocale(locale.LC_ALL, "")
for message in (
    "Object does not exist at path “%s”",
    "No such interface “%s” on object at path %s",
):
    print(GLib.dgettext("glib20", message))
window = Gtk.Window(title="Waldo removable element")
window.set_child(Gtk.Button(label="Waldo removable button"))
window.present()
loop = GLib.MainLoop()


def read_command(_source, _condition):
    if sys.stdin.readline() == "remove\n":
        window.set_child(Gtk.Label(label="Waldo replacement"))
        return GLib.SOURCE_CONTINUE
    loop.quit()
    return GLib.SOURCE_REMOVE


GLib.io_add_watch(sys.stdin, GLib.PRIORITY_DEFAULT, GLib.IO_IN | GLib.IO_HUP, read_command)
loop.run()
