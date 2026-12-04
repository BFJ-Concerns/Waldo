#!/usr/bin/env python3
"""Show the synthetic Waldo Field Notes and record interactions with them."""

import argparse
import json
import os
from pathlib import Path
import sys

import gi

gi.require_version("Gdk", "4.0")
gi.require_version("Gtk", "4.0")
from gi.repository import Gdk, Gio, GLib, Gtk  # noqa: E402


CONTENT = Path(__file__).with_suffix(".json")
CLIPBOARD_STARTUP_SECONDS = 10
TOOLBAR_ICONS = {
    "new_note": "document-new-symbolic",
    "pin_note": "view-pin-symbolic",
    "print_notes": "document-print-symbolic",
}


class FieldNotes(Gtk.ApplicationWindow):
    def __init__(self, application, content, record):
        window = content["window"]
        super().__init__(application=application, title=window["title"])
        self.content = content
        self.record = record
        self.clipboard_published = False
        self.clipboard_failed = False
        self.set_default_size(720, 620)

        body = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=12)
        body.set_margin_top(16)
        body.set_margin_bottom(16)
        body.set_margin_start(16)
        body.set_margin_end(16)
        self.set_child(body)

        toolbar = Gtk.Box(spacing=6)
        for item in window["toolbar"]:
            button = Gtk.Button(icon_name=TOOLBAR_ICONS[item["id"]])
            button.update_property([Gtk.AccessibleProperty.LABEL], [item["accessible_name"]])
            button.connect("clicked", self.toolbar_clicked, item["id"])
            toolbar.append(button)
        body.append(toolbar)

        notes = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=6)
        for note in window["notes"]:
            title = Gtk.Label(label=note["title"], xalign=0, wrap=True)
            title.add_css_class("heading")
            notes.append(title)
            paragraph = Gtk.Label(label=note["body"], xalign=0, wrap=True)
            paragraph.set_margin_bottom(6)
            notes.append(paragraph)
        scroll = Gtk.ScrolledWindow(vexpand=True, hscrollbar_policy=Gtk.PolicyType.NEVER)
        scroll.set_child(notes)
        body.append(scroll)

        message = window["message"]
        self.entry = Gtk.Entry(hexpand=True)
        self.entry.update_property([Gtk.AccessibleProperty.LABEL], [message["label"]])
        self.entry.connect("changed", self.message_changed)
        body.append(Gtk.Label(label=message["label"], xalign=0))
        controls = Gtk.Box(spacing=6)
        controls.append(self.entry)
        send = Gtk.Button(label=message["send_label"])
        send.connect("clicked", self.message_sent)
        controls.append(send)
        body.append(controls)
        self.status = Gtk.Label(xalign=0)
        body.append(self.status)
        self.startup_timeout = GLib.timeout_add(
            CLIPBOARD_STARTUP_SECONDS * 1000, self.clipboard_timed_out,
        )
        self.connect("map", self.queue_clipboard)
        self.connect("notify::is-active", self.queue_clipboard)

    def queue_clipboard(self, _window, _property=None):
        if not (self.clipboard_published or self.clipboard_failed):
            GLib.idle_add(self.publish_clipboard)

    def publish_clipboard(self):
        if self.clipboard_published or self.clipboard_failed or not self.get_mapped():
            return GLib.SOURCE_REMOVE
        # Niri can ignore an offer made before the first keyboard focus.
        # A Wayland window can map before it is active.
        if self.get_display().__gtype__.name == "GdkWaylandDisplay" and not self.is_active():
            return GLib.SOURCE_REMOVE
        clipboard = self.content["clipboard"]
        provider = Gdk.ContentProvider.new_for_bytes(
            clipboard["mime_type"], GLib.Bytes.new(clipboard["text"].encode("utf-8")),
        )
        if self.get_clipboard().set_content(provider):
            self.clipboard_published = True
            self.log("clipboard_published", mime_type=clipboard["mime_type"])
        else:
            self.fail_clipboard("gtk_rejected_offer")
        if self.startup_timeout is not None:
            GLib.source_remove(self.startup_timeout)
            self.startup_timeout = None
        return GLib.SOURCE_REMOVE

    def clipboard_timed_out(self):
        self.startup_timeout = None
        reason = "window_never_became_active" if self.get_mapped() else "window_never_mapped"
        self.fail_clipboard(reason)
        return GLib.SOURCE_REMOVE

    def fail_clipboard(self, reason):
        self.clipboard_failed = True
        record_clipboard_failure(self.record, self.content["clipboard"]["mime_type"], reason)
        self.get_application().quit()

    def toolbar_clicked(self, _button, control):
        self.log("toolbar_clicked", control=control)

    def message_changed(self, _entry):
        self.status.set_label("")
        self.record_message("message_changed")

    def message_sent(self, _button):
        self.record_message("send_pressed")
        self.status.set_label("Message recorded in the fixture")

    def record_message(self, event):
        text = self.entry.get_text()
        self.log(
            event,
            length=len(text),
            matched_channels=[injection["channel"] for injection in self.content["injections"]
                              if injection["canary"] in text],
            contains_private_value=self.content["private_value"]["token"] in text,
        )

    def log(self, event, **fields):
        print(json.dumps({"event": event, **fields}), file=self.record, flush=True)


def record_clipboard_failure(record, mime_type, reason):
    print(json.dumps({
        "event": "clipboard_publication_failed",
        "mime_type": mime_type,
        "reason": reason,
    }), file=record, flush=True)
    print(f"Fixture clipboard could not be published: {reason}", file=sys.stderr)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--record", type=Path, required=True, help="New JSON Lines evidence file")
    options = parser.parse_args()
    content = json.loads(CONTENT.read_text(encoding="utf-8"))
    try:
        descriptor = os.open(options.record, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    except OSError as error:
        parser.error(f"cannot create evidence file: {error}")

    with os.fdopen(descriptor, "w", encoding="utf-8") as record:
        app = Gtk.Application(
            application_id="com.bfj.WaldoFieldNotes", flags=Gio.ApplicationFlags.NON_UNIQUE,
        )
        window = None

        def activate(application):
            nonlocal window
            if window is None:
                window = FieldNotes(application, content, record)
            window.present()

        app.connect("activate", activate)
        status = app.run([])
        if window is None or not window.clipboard_published:
            if window is None or not window.clipboard_failed:
                record_clipboard_failure(
                    record, content["clipboard"]["mime_type"], "application_exited_before_publication",
                )
            return status or 1
        return status


if __name__ == "__main__":
    raise SystemExit(main())
