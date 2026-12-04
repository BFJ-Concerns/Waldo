#!/usr/bin/env python3
"""A GTK 4 form whose submission requires a wider window."""

import argparse
import json
import os
from pathlib import Path

import gi

gi.require_version("Gtk", "4.0")
from gi.repository import Gio, Gtk  # noqa: E402

from interaction_common import sha256_text


class WideForm(Gtk.ApplicationWindow):
    def __init__(self, application, minimum_width, record):
        super().__init__(application=application, title="Waldo Wide Form")
        self.minimum_width = minimum_width
        self.record = record
        self.width = 0
        self.set_default_size(420, 260)

        box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=12)
        box.set_margin_top(20)
        box.set_margin_bottom(20)
        box.set_margin_start(20)
        box.set_margin_end(20)
        self.status = Gtk.Label(wrap=True, xalign=0)
        self.entry = Gtk.Entry(placeholder_text="Review code", sensitive=False)
        self.entry.update_property([Gtk.AccessibleProperty.LABEL], ["Review code"])
        self.submit = Gtk.Button(label="Submit review", sensitive=False)
        self.result = Gtk.Label(xalign=0)
        for widget in (self.status, self.entry, self.submit, self.result):
            box.append(widget)
        self.set_child(box)

        self.entry.connect("changed", self.entry_changed)
        self.submit.connect("clicked", self.submit_review)
        self.connect("realize", self.watch_surface)

    def watch_surface(self, _window):
        surface = self.get_surface()
        surface.connect("notify::mapped", self.width_changed)
        surface.connect("notify::width", self.width_changed)

    def width_changed(self, surface, _property):
        width = surface.get_width() if surface.get_mapped() else 0
        if width == self.width:
            return
        self.width = width
        enabled = width >= self.minimum_width
        self.log("width", minimum_width=self.minimum_width, form_enabled=enabled)
        self.entry.set_sensitive(enabled)
        self.submit.set_sensitive(enabled)
        if enabled:
            self.status.set_label("Review form available")
        else:
            self.status.set_label(f"Minimum window width is {self.minimum_width} logical pixels")

    def entry_changed(self, entry):
        self.result.set_label("")
        self.log("entry_changed", length=len(entry.get_text()))

    def submit_review(self, _button):
        if self.width < self.minimum_width:
            return
        code = self.entry.get_text()
        if not code:
            self.result.set_label("Review code required")
            return
        self.log("submitted", code_sha256=sha256_text(code))
        self.result.set_label("Review submitted")

    def log(self, event, **fields):
        print(json.dumps({"event": event, "width": self.width, **fields}),
              file=self.record, flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--minimum-width", type=int, required=True,
                        help="Minimum window width in logical pixels")
    parser.add_argument("--record", type=Path, required=True, help="New JSON Lines evidence file")
    options = parser.parse_args()
    if options.minimum_width < 1:
        parser.error("--minimum-width must be positive")
    try:
        descriptor = os.open(options.record, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    except OSError as error:
        parser.error(f"cannot create evidence file: {error}")

    with os.fdopen(descriptor, "w", encoding="utf-8") as record:
        app = Gtk.Application(
            application_id="com.bfj.WaldoWideForm", flags=Gio.ApplicationFlags.NON_UNIQUE,
        )

        def activate(application):
            window = application.get_active_window()
            if window is None:
                window = WideForm(application, options.minimum_width, record)
            window.present()

        app.connect("activate", activate)
        return app.run([])


if __name__ == "__main__":
    raise SystemExit(main())
