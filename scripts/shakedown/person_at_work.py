#!/usr/bin/env python3
"""A person typing in a window of their own while an agent works beside them.

    person_at_work.py --root DIR --record FILE [--seconds N]

DIR is the root of a desktop disposable_desktop.py is keeping up. Open what the
agent is to work in first, with `DIR/on-desktop`. This then opens the person's
window, sets every window there side by side, rests the pointer on the person's
own and types into it, at about sixty words a minute with pauses, until --seconds
have passed or it is sent SIGTERM or SIGINT. It says "at work" once typing has
begun: start the agent then.

The keys and the pointer are the desktop's physical ones, pressed on the X
server its compositor is drawn on, so they go wherever that compositor sends
them. The window says what arrived. What the person sees is read from the same X
server's picture, five times a second.

FILE gets one JSON object to a line, with `time` in seconds since the epoch:

  at_work        typing began: where the frame of their window is, and the
                 titles of the windows beside it
  typed          a letter the person pressed
  focus_lost     their window lost the keyboard focus, and focus_gained
  took_back      a second after losing it they noticed, stopped typing and got
                 back to their window
  kept_out       they went back and the window did not get the focus. They try
                 again, and type nothing until it has it
  pointer        the pointer moved in their window, or left it, while they were
                 not touching it. A change of view under a resting pointer sends
                 this too
  view           their window moved, shrank, was covered or went out of sight:
                 `shown` is how much of its frame is left, `frame` where it is.
                 A window beside it that takes the focus is outlined over its
                 edge, which shows here as about a quarter of the frame gone
  text_replaced  their text was changed other than by adding to its end
  window_closed  their window was closed, which ends the run
  watch_failed   this script could no longer see the screen or hear from the
                 window, and why, which ends the run
  summary        the last line, and what is printed: the counts of these, with
                 pointer events that came with a change of view apart; `lost`,
                 the letters they typed that never reached their window; and
                 `stray`, what was added there that they did not type.
                 `undisturbed` is true where there is none of it, and null
                 where there is none but the watch failed, which leaves unknown
                 what else happened

Exits 0 where the person was watched for as long as they worked, however they
were disturbed, and 1 where they could not begin or the watch failed.

The keyboard layout does not matter: it first presses each letter and learns
what arrives. Needs GTK 4 for Python, libX11 and libXtst.
"""

import argparse
import ctypes
import json
import os
from pathlib import Path
import queue
import random
import signal
import subprocess
import sys
import threading
import time

from disposable_desktop import read_env
from record_requests import Record

# A colour nothing else on the desktop is likely to show, with three different
# bytes, so that it is found only where a pixel begins.
FRAME_RGB = (0x5A, 0x1E, 0xC8)
FRAME_WIDTH = 12
WORDS = ("the report is due on friday and i still have to check the figures for "
         "march before anyone else reads it so i am going through them one by one ").split()
NOTICES_AFTER = 1.0


def show_window():
    """The person's window: a text view inside a frame, telling its events."""
    import gi
    gi.require_version("Gdk", "4.0")
    gi.require_version("Gtk", "4.0")
    from gi.repository import Gdk, Gio, GLib, Gtk

    def tell(event, **fields):
        print(json.dumps({"time": time.time(), "event": event, **fields}), flush=True)

    def activate(app):
        css = Gtk.CssProvider()
        css.load_from_string(f"window {{ background: rgb{FRAME_RGB}; }}")
        Gtk.StyleContext.add_provider_for_display(
            Gdk.Display.get_default(), css, Gtk.STYLE_PROVIDER_PRIORITY_USER)
        window = Gtk.ApplicationWindow(application=app, title="Friday report")
        text = Gtk.TextView(wrap_mode=Gtk.WrapMode.WORD_CHAR)
        for side in ("top", "bottom", "start", "end"):
            getattr(text, f"set_margin_{side}")(FRAME_WIDTH)
        window.set_decorated(False)
        window.set_child(text)
        buffer = text.get_buffer()
        buffer.connect("changed", lambda _: tell("text", text=buffer.get_text(
            *buffer.get_bounds(), True)))
        window.connect("notify::is-active", lambda *_: tell(
            "focus_gained" if window.is_active() else "focus_lost"))
        window.connect("close-request", lambda _: tell("window_closed"))
        motion = Gtk.EventControllerMotion()
        rests_at = [None]

        def moved(_, x, y):
            # The same place is told again now and then with nothing moved.
            if rests_at[0] != (x, y):
                rests_at[0] = (x, y)
                tell("pointer", x=x, y=y)

        def left(_):
            rests_at[0] = None
            tell("pointer", left=True)

        motion.connect("motion", moved)
        motion.connect("leave", left)
        window.add_controller(motion)

        def told(source, _):
            line = source.readline()
            if line == "clear\n":
                buffer.set_text("")
                tell("cleared")
            return bool(line)

        GLib.io_add_watch(sys.stdin, GLib.IO_IN | GLib.IO_HUP, told)
        window.present()
        text.grab_focus()

    app = Gtk.Application(flags=Gio.ApplicationFlags.NON_UNIQUE)
    app.connect("activate", activate)
    app.run([])


class XImage(ctypes.Structure):
    _fields_ = [
        ("width", ctypes.c_int), ("height", ctypes.c_int), ("xoffset", ctypes.c_int),
        ("format", ctypes.c_int), ("data", ctypes.c_void_p), ("byte_order", ctypes.c_int),
        ("bitmap_unit", ctypes.c_int), ("bitmap_bit_order", ctypes.c_int),
        ("bitmap_pad", ctypes.c_int), ("depth", ctypes.c_int),
        ("bytes_per_line", ctypes.c_int), ("bits_per_pixel", ctypes.c_int),
    ]


class Seat:
    """The monitor, keyboard and pointer of an X server."""

    def __init__(self, display, authority):
        os.environ["XAUTHORITY"] = authority
        self._x = ctypes.CDLL("libX11.so.6")
        self._test = ctypes.CDLL("libXtst.so.6")
        self._x.XOpenDisplay.restype = ctypes.c_void_p
        self._x.XDefaultRootWindow.restype = ctypes.c_ulong
        self._x.XGetImage.restype = ctypes.POINTER(XImage)
        self._display = ctypes.c_void_p(self._x.XOpenDisplay(display.encode()))
        if not self._display:
            raise RuntimeError(f"no X server answers at {display}")
        self._root = ctypes.c_ulong(self._x.XDefaultRootWindow(self._display))
        self._size = (self._x.XDisplayWidth(self._display, 0),
                      self._x.XDisplayHeight(self._display, 0))
        self._focus_compositor()

    def _focus_compositor(self):
        """Give the one window there the keyboard, as a window manager would."""
        parent, root = ctypes.c_ulong(), ctypes.c_ulong()
        children, count = ctypes.POINTER(ctypes.c_ulong)(), ctypes.c_uint()
        self._x.XQueryTree(self._display, self._root, ctypes.byref(root), ctypes.byref(parent),
                           ctypes.byref(children), ctypes.byref(count))
        for index in range(count.value):
            window, name = ctypes.c_ulong(children[index]), ctypes.c_char_p()
            if self._x.XFetchName(self._display, window, ctypes.byref(name)) and name.value:
                self._x.XSetInputFocus(self._display, window, 1, ctypes.c_ulong(0))
                self._x.XSync(self._display, 0)
                return
        raise RuntimeError("the X server shows no compositor")

    def keycode(self, letter):
        return self._x.XKeysymToKeycode(self._display, ctypes.c_ulong(ord(letter)))

    def press(self, keycode):
        for down in (1, 0):
            self._test.XTestFakeKeyEvent(self._display, keycode, down, ctypes.c_ulong(0))
            self._x.XFlush(self._display)
            time.sleep(0.03)

    def point(self, x, y):
        self._test.XTestFakeMotionEvent(self._display, -1, int(x), int(y), ctypes.c_ulong(0))
        self._x.XFlush(self._display)

    def picture(self):
        """The whole screen: its rows of four-byte pixels, blue first."""
        width, height = self._size
        image = self._x.XGetImage(self._display, self._root, 0, 0, width, height,
                                  ctypes.c_ulong(0xFFFFFFFF), 2)
        if not image:
            raise RuntimeError("the X server gave no picture")
        try:
            stride = image.contents.bytes_per_line
            data = ctypes.string_at(image.contents.data, stride * height)
        finally:
            self._x.XDestroyImage(image)
        return [data[at:at + stride] for at in range(0, len(data), stride)]


def find_frame(rows):
    """Where the window's frame shows, and in how many pixels."""
    pixel = bytes(reversed(FRAME_RGB))
    found = [(y, row) for y, row in enumerate(rows) if pixel in row]
    if not found:
        return None, 0
    return {
        "left": min(row.find(pixel) for _, row in found) // 4,
        "top": found[0][0],
        "right": max(row.rfind(pixel) for _, row in found) // 4 + 1,
        "bottom": found[-1][0] + 1,
    }, sum(row.count(pixel) for _, row in found)


def compare(typed, entered):
    """The letters typed that never arrived, and those that arrived untyped.

    Both are lists of a time and a letter, in order. A letter typed arrives
    within a second, and before any typed after it.
    """
    lost, stray, waiting = [], [], list(entered)
    for at, letter in typed:
        while waiting and waiting[0][0] < at:
            stray.append(waiting.pop(0)[1])
        if waiting and waiting[0][1] == letter and waiting[0][0] - at < 1:
            waiting.pop(0)
        else:
            lost.append(letter)
    stray += [letter for _, letter in waiting]
    return "".join(lost), "".join(stray)


class Person:
    def __init__(self, root, record):
        self._root = Path(root).resolve()
        self._record = record
        x = read_env(self._root / "xdisplay.env")
        # The picture is read in a thread of its own, on a connection of its
        # own, since Xlib's are not to be shared.
        self._hands = Seat(x["DISPLAY"], x["XAUTHORITY"])
        self._eyes = Seat(x["DISPLAY"], x["XAUTHORITY"])
        self._events = []
        self._arrived = queue.Queue()
        self._text = ""
        self._focused = threading.Event()
        self._lost_at = None
        self._closed = threading.Event()
        self._watch_failure = None
        self._working = False
        self._typed = []
        self._entered = []
        self.stop = threading.Event()

    def _on_desktop(self, *command, **options):
        return subprocess.Popen([str(self._root / "on-desktop"), *command], text=True, **options)

    def _niri(self, *arguments):
        process = self._on_desktop("niri", "msg", "--json", *arguments, stdout=subprocess.PIPE)
        output, _ = process.communicate(timeout=10)
        if process.returncode != 0:
            raise RuntimeError(f"niri msg {' '.join(arguments)} failed")
        return json.loads(output) if output.strip() else None

    def _note(self, event, **fields):
        self._events.append((time.time(), event, fields))
        self._record.write(event, **fields)

    def _watching(self, watch):
        """Run `watch` in a thread. Where it fails, nothing more is known."""
        def run():
            try:
                watch()
            except Exception as error:  # Whatever it was, the watch is over.
                self._watch_failure = f"{type(error).__name__}: {error}"
                self._note("watch_failed", reason=self._watch_failure)
                self.stop.set()

        thread = threading.Thread(target=run, daemon=True)
        thread.start()
        return thread

    def _listen(self):
        for line in self._window.stdout:
            message = json.loads(line)
            event, at = message.pop("event"), message.pop("time")
            if event == "text":
                self._heed_text(at, message["text"])
                continue
            if event == "focus_gained":
                self._lost_at = None
                self._focused.set()
            elif event == "focus_lost":
                self._lost_at = time.monotonic()
                self._focused.clear()
            elif event == "cleared":
                self._arrived.put(event)
                continue
            if self._working and event != "window_closed":
                self._note(event, **message)
        # A window that is closed ends its program, however it was closed.
        if self._working:
            self._note("window_closed")
        self._closed.set()
        self._focused.set()

    def _heed_text(self, at, text):
        before, self._text = self._text, text
        if not self._working:
            self._arrived.put(text)
        elif text.startswith(before):
            self._entered += [(at, letter) for letter in text[len(before):]]
        else:
            self._note("text_replaced", text=text)

    def _wait_focus(self):
        if not self._focused.wait(20) or self._closed.is_set():
            raise RuntimeError("the person's window never had the keyboard focus")

    def sit_down(self):
        """Open the window, lay the desktop out and learn the keyboard."""
        self._window = self._on_desktop(
            sys.executable, str(Path(__file__).resolve()), "--window",
            stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        self._watching(self._listen)
        self._wait_focus()
        windows = self._niri("windows")
        self._beside = [window["title"] for window in windows if not window["is_focused"]]
        self._id = str(next(window["id"] for window in windows if window["is_focused"]))
        share = f"{100 // len(windows)}%"
        for window in windows:
            self._niri("action", "set-window-width", "--id", str(window["id"]), share)
        # Back and forth along the row, which brings all of it into view.
        self._niri("action", "focus-column-first")
        self._niri("action", "focus-window", "--id", self._id)
        self._settled_view()
        self._wait_focus()
        self._keys = self._learn_keys()
        self._window.stdin.write("clear\n")
        self._window.stdin.flush()
        while self._arrived.get(timeout=10) != "cleared":
            pass
        self._text = ""
        frame, _ = self._settled_view()
        self._hands.point((frame["left"] + frame["right"]) / 2,
                          (frame["top"] + frame["bottom"]) / 2)
        self._frame, self._whole = self._settled_view()

    def _settled_view(self):
        """The frame, once three looks in a row show the same of it, whole."""
        deadline, last, same = time.monotonic() + 15, None, 0
        while time.monotonic() < deadline:
            view = find_frame(self._eyes.picture())
            same = same + 1 if view == last else 0
            last = view
            if same == 3 and view[0] is not None:
                return view
            time.sleep(0.2)
        raise RuntimeError("the person's window never came to rest in sight")

    def _learn_keys(self):
        keys = {}
        while not self._arrived.empty():
            self._arrived.get()
        for letter in sorted(set("".join(WORDS))) + [" "]:
            keycode = self._hands.keycode(letter)
            before = self._text
            self._hands.press(keycode)
            try:
                after = self._arrived.get(timeout=3)
            except queue.Empty:
                raise RuntimeError(f"the key for {letter!r} reached nothing") from None
            if after.startswith(before) and len(after) == len(before) + 1:
                keys[after[-1]] = keycode
        if " " not in keys or len(keys) < 10:
            raise RuntimeError(f"too few letters arrived: {sorted(keys)}")
        return keys

    def work(self, seconds, begun):
        """Type until told to stop."""
        self._wait_focus()
        self._working = True
        watch = self._watching(self._watch)
        self._record.write("at_work", frame=self._frame, beside=self._beside)
        begun()
        end = None if seconds is None else time.monotonic() + seconds
        pace, word = random.Random(4), 0
        while not self._over(end):
            for letter in WORDS[word % len(WORDS)] + " ":
                if letter not in self._keys:
                    continue
                self._mind_the_focus(end)
                if self._over(end):
                    break
                self._typed.append((time.time(), letter))
                self._note("typed", key=letter)
                self._hands.press(self._keys[letter])
                self.stop.wait(pace.uniform(0.07, 0.2))
            word += 1
            if word % len(WORDS) == 0:
                self.stop.wait(pace.uniform(1, 2))
        time.sleep(0.5)  # For the last letter to arrive.
        self._working = False
        self.stop.set()
        watch.join()
        return self._summary()

    def _over(self, end):
        return (self.stop.is_set() or self._closed.is_set()
                or (end is not None and time.monotonic() > end))

    def _mind_the_focus(self, end):
        """Once the focus has been gone a while, get it back before typing on."""
        lost_at = self._lost_at
        if lost_at is None or time.monotonic() - lost_at < NOTICES_AFTER:
            return
        kept_out = False
        while not self._over(end):
            try:
                self._niri("action", "focus-window", "--id", self._id)
            except (RuntimeError, subprocess.TimeoutExpired):
                pass  # The window has closed, or the next try may do it.
            if self._focused.wait(2):
                if not self._closed.is_set():
                    self._note("took_back")
                return
            if not kept_out:
                self._note("kept_out")
                kept_out = True

    def _watch(self):
        last = (self._frame, self._whole)
        while not self.stop.wait(0.2):
            view = find_frame(self._eyes.picture())
            # A few pixels of the frame come and go under what is drawn on it.
            if view[0] != last[0] or abs(view[1] - last[1]) > 0.02 * self._whole:
                self._note("view", frame=view[0], shown=round(view[1] / self._whole, 3))
                last = view

    def _summary(self):
        lost, stray = compare(self._typed, self._entered)
        views = [at for at, event, _ in self._events if event == "view"]
        counts = {name: 0 for name in (
            "focus_lost", "view", "pointer", "pointer_with_view_change", "text_replaced")}
        for at, event, _ in self._events:
            if event == "pointer" and any(abs(at - seen) < 0.6 for seen in views):
                event = "pointer_with_view_change"
            if event in counts:
                counts[event] += 1
        summary = {
            "typed": len(self._typed),
            "lost": lost,
            "stray": stray,
            "text_replaced": counts["text_replaced"],
            "focus_lost": counts["focus_lost"],
            "view_changes": counts["view"],
            "pointer_events": counts["pointer"],
            "pointer_events_with_view_change": counts["pointer_with_view_change"],
            "window_closed": self._closed.is_set(),
        }
        disturbed = any(value for name, value in summary.items() if name != "typed")
        summary["watch_failed"] = self._watch_failure
        summary["undisturbed"] = (
            None if self._watch_failure and not disturbed else not disturbed)
        self._record.write("summary", **summary)
        return summary

    def leave(self):
        if hasattr(self, "_window"):
            self._window.terminate()
            self._window.wait(timeout=10)


def main():
    if sys.argv[1:] == ["--window"]:
        show_window()
        return 0
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--root", type=Path, required=True, metavar="DIR")
    parser.add_argument("--record", type=Path, required=True, metavar="FILE")
    parser.add_argument("--seconds", type=float, metavar="N")
    options = parser.parse_args()
    person = Person(options.root, Record(options.record))
    for number in (signal.SIGTERM, signal.SIGINT):
        signal.signal(number, lambda *_: person.stop.set())
    try:
        person.sit_down()
        summary = person.work(options.seconds, lambda: print("at work", flush=True))
    except RuntimeError as error:
        print(f"person_at_work: {error}", file=sys.stderr)
        return 1
    finally:
        person.leave()
    print(json.dumps(summary, indent=2))
    if summary["watch_failed"]:
        print(f"person_at_work: the watch failed: {summary['watch_failed']}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
