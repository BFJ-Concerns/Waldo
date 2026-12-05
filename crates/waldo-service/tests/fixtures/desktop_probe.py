"""A full-screen colour, accessible label and input log for one nested desktop."""

import json
import os
from pathlib import Path
import socket
import struct
import subprocess
import sys


def launch():
    """Request adoption from the process that will become the application."""
    endpoint, schema, desktop, *probe_args = sys.argv[2:]
    with socket.socket(socket.AF_UNIX) as client:
        client.settimeout(10)
        client.connect(endpoint)
        with client.makefile("rb") as reader:
            def request(message):
                body = json.dumps(message).encode()
                client.sendall(struct.pack(">I", len(body)) + body)
                length, = struct.unpack(">I", reader.read(4))
                return json.loads(reader.read(length))

            hello = request(dict(type="hello", request_id=1,
                                 schema_major=int(schema), client_id="desktop-probe"))
            assert hello["type"] == "connected", hello
            prepared = request(dict(type="prepare_launch", request_id=2,
                                    request=dict(desktop_id=desktop)))
            assert prepared["type"] == "launch_prepared", prepared
    environment = os.environ.copy()
    for name in prepared["result"]["unset"]:
        environment.pop(name, None)
    environment.update(prepared["result"]["set"])
    os.execve(sys.executable, [sys.executable, __file__, "probe", *probe_args], environment)


def probe():
    import gi

    gi.require_version("Gtk", "4.0")
    gi.require_version("Gdk", "4.0")
    from gi.repository import Gdk, Gio, GLib, Gtk

    marker, red, green, blue, log_name = sys.argv[2:]
    log = Path(log_name)
    log.with_suffix(".display").write_text(json.dumps(os.environ.get("DISPLAY")))
    descendant = subprocess.Popen(["sleep", "90"], start_new_session=True)
    log.with_suffix(".pid").write_text(str(descendant.pid))

    def record(event):
        with log.open("a") as output:
            print(event, file=output)

    def activate(app):
        window = Gtk.ApplicationWindow(application=app, title=marker)
        overlay = Gtk.Overlay()
        drawing = Gtk.Box()
        drawing.add_css_class("probe")
        css = Gtk.CssProvider()
        css.load_from_data(f".probe {{ background-color: rgb({red},{green},{blue}); }}".encode())
        Gtk.StyleContext.add_provider_for_display(
            window.get_display(), css, Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION
        )
        overlay.set_child(drawing)
        label = Gtk.Label(label=marker, halign=Gtk.Align.START, valign=Gtk.Align.START)
        overlay.add_overlay(label)
        window.set_child(overlay)

        click = Gtk.GestureClick(button=1)
        click.connect("pressed", lambda _, count, x, y: record(f"press {count} {x:.0f} {y:.0f}"))
        click.connect("released", lambda _, count, x, y: record(f"release {count} {x:.0f} {y:.0f}"))
        drawing.add_controller(click)

        def motion(controller, x, y):
            if controller.get_current_event_state() & Gdk.ModifierType.BUTTON1_MASK:
                with log.with_suffix(".drag").open("a") as output:
                    print(f"{x:.0f} {y:.0f}", file=output)

        pointer = Gtk.EventControllerMotion()
        pointer.connect("motion", motion)
        drawing.add_controller(pointer)

        def key_pressed(_controller, keyval, _keycode, _state):
            record(f"key {Gdk.keyval_name(keyval)}")
            return False

        keyboard = Gtk.EventControllerKey()
        keyboard.connect("key-pressed", key_pressed)
        window.add_controller(keyboard)
        window.fullscreen()
        window.present()

        def read_clipboard():
            if not log.with_suffix(".read-clipboard").exists():
                return GLib.SOURCE_CONTINUE

            def save_text(clipboard, result):
                temporary = log.with_suffix(".clipboard-tmp")
                temporary.write_text(clipboard.read_text_finish(result) or "")
                temporary.replace(log.with_suffix(".clipboard"))

            window.get_display().get_clipboard().read_text_async(None, save_text)
            return GLib.SOURCE_REMOVE

        GLib.timeout_add(20, read_clipboard)

    # Each probe opens its own window, even beside another on its desktop.
    application = Gtk.Application(
        application_id="org.example.WaldoDesktopProbe",
        flags=Gio.ApplicationFlags.NON_UNIQUE,
    )
    application.connect("activate", activate)
    application.run([])


if sys.argv[1] == "launch":
    launch()
else:
    if sys.argv[1] == "ambient":
        assert sys.stdin.readline() == "start\n"
    probe()
