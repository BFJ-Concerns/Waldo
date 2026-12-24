"""A GTK 4 window with a list and a drop-down, whose title says what each holds."""

import gi

gi.require_version("Gtk", "4.0")
from gi.repository import Gtk  # noqa: E402


def activate(application):
    listed = Gtk.ListBox()
    for name in ("Apple", "Banana"):
        listed.append(Gtk.Label(label=name))
    dropped = Gtk.DropDown.new_from_strings(["Small", "Medium"])
    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
    box.append(listed)
    box.append(dropped)
    window = Gtk.ApplicationWindow(application=application, child=box)

    def tell(*_):
        row = listed.get_selected_row()
        fruit = row.get_child().get_label() if row else "none"
        size = dropped.get_selected_item().get_string()
        window.set_title(f"Waldo choices: {fruit}, {size}")

    listed.connect("row-selected", tell)
    dropped.connect("notify::selected", tell)
    tell()
    window.present()


application = Gtk.Application(application_id="org.waldo.Choices")
application.connect("activate", activate)
application.run()
