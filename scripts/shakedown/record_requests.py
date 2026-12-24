#!/usr/bin/env python3
"""Record what reaches a Waldo controller, and when.

Stands between Waldo's clients and a controller: clients connect to --listen,
and every byte goes on to --controller and back unchanged. Each request is
written to --record as it is read, before the controller has it, one JSON
object to a line:

  {"time": 1766600000.123, "event": "request", "connection": 2,
   "kind": "observe", "desktop": "live", "is_live": true, "request_id": 4}

`time` is seconds since the epoch, the clock the other tools here write, so a
line can be set beside the time of the person's yes. `desktop` is what the
request named: `live`, `private`, a desktop's identifier, or null where that
kind of request names none. An Act names none: it cites an observation, and
the record gives it the desktop that observation was of. `is_live` says whether
that is the live desktop, and is null where the record cannot tell. The
controller's answers appear as `answer` lines, with the kind of the answer and
the code of a refusal. An Act lists the types of its actions. What was typed,
read or pictured is never written.

Only what comes through this socket is recorded, so point everything that is to
be judged at it. A request Waldo's MCP server refused by itself, as it does the
live desktop's without a yes, never reached a controller and is not here.

A controller answering `waldo launch` takes in the process at the other end of
the connection, so that the program ends with its desktop. That would be the
recorder. Each connection therefore has a process of its own here, which hands
the program over before passing the answer on.

`disposable_desktop.py` runs one of these in front of its controller.
"""

import argparse
import json
import multiprocessing
from pathlib import Path
import signal
import socket
import struct
import subprocess
import sys
import threading
import time

# As the controller's own limit, in crates/waldo-socket.
MAX_FRAME_BYTES = 64 * 1024 * 1024


class Record:
    """A file of JSON lines, each stamped as it is written."""

    def __init__(self, path):
        self._file = open(path, "a", encoding="utf-8", buffering=1)
        self._lock = threading.Lock()

    def write(self, event, **fields):
        with self._lock:
            self._file.write(json.dumps({"time": time.time(), "event": event, **fields}) + "\n")


def read_exactly(stream, size):
    """The next `size` bytes, or None where the stream ended first."""
    data = bytearray()
    while len(data) < size:
        chunk = stream.recv(size - len(data))
        if not chunk:
            return None
        data += chunk
    return bytes(data)


def frames(stream):
    """Each frame of a connection: its bytes as they came, and its message."""
    while (prefix := read_exactly(stream, 4)) is not None:
        size = struct.unpack(">I", prefix)[0]
        if size > MAX_FRAME_BYTES:
            raise ValueError(f"a frame of {size} bytes is over the protocol's limit")
        payload = read_exactly(stream, size)
        if payload is None:
            return
        try:
            message = json.loads(payload)
        except ValueError:
            message = None
        yield prefix + payload, message if isinstance(message, dict) else {}


def attach_to_own_scope(process):
    """Move `process` into the systemd scope this one was moved to."""
    scope = Path(Path("/proc/self/cgroup").read_text().strip().rpartition(":")[2]).name
    subprocess.run(
        ["busctl", "--user", "--timeout=5s", "call", "org.freedesktop.systemd1",
         "/org/freedesktop/systemd1", "org.freedesktop.systemd1.Manager",
         "AttachProcessesToUnit", "ssau", scope, "", "1", str(process)],
        check=True, capture_output=True, text=True)


class Relay:
    """One connection: its two directions, and what they say of desktops."""

    def __init__(self, client, controller, record, connection):
        self._client = client
        self._controller = controller
        self._record = record
        self._connection = connection
        self._lock = threading.Lock()
        self._live_desktop = None
        self._observed_on = {}

    def run(self):
        signal.signal(signal.SIGTERM, signal.SIG_DFL)
        controller = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            controller.connect(str(self._controller))
        except OSError as error:
            self._write("controller_unreachable", reason=str(error))
            return
        self._write("connected")
        answers = threading.Thread(
            target=self._forward, args=(controller, self._client, self._answer), daemon=True)
        answers.start()
        self._forward(self._client, controller, self._request)
        answers.join()
        self._write("disconnected")

    def _write(self, event, **fields):
        self._record.write(event, connection=self._connection, **fields)

    def _forward(self, source, target, note):
        try:
            for raw, message in frames(source):
                note(message)
                target.sendall(raw)
        except (OSError, ValueError) as error:
            self._write("broken", reason=str(error))
        # The other side reads the end of this one, and ends in its turn.
        for stream, how in ((target, socket.SHUT_WR), (source, socket.SHUT_RD)):
            try:
                stream.shutdown(how)
            except OSError:
                pass

    def _request(self, message):
        kind = message.get("type")
        if kind == "hello":
            return
        request = message.get("request")
        request = request if isinstance(request, dict) else {}
        selector = request.get("desktop")
        if isinstance(selector, dict):
            desktop = selector.get("desktop_id") or selector.get("type")
        else:
            desktop = request.get("desktop_id")
        fields = {}
        with self._lock:
            if kind == "act":
                desktop = self._observed_on.get(request.get("observation_id"))
                actions = request.get("actions")
                fields["actions"] = [
                    action.get("type") for action in actions if isinstance(action, dict)
                ] if isinstance(actions, list) else []
            is_live = self._is_live(desktop)
        self._write("request", kind=kind, desktop=desktop, is_live=is_live,
                    request_id=message.get("request_id"), **fields)

    def _is_live(self, desktop):
        if desktop in ("live", "private"):
            return desktop == "live"
        if desktop is None or self._live_desktop is None:
            return None
        return desktop == self._live_desktop

    def _answer(self, message):
        kind = message.get("type")
        if kind == "connected":
            with self._lock:
                self._live_desktop = message.get("live_desktop") or self._live_desktop
            return
        result = message.get("result")
        observation = message.get("observation") or (
            result.get("observation") if isinstance(result, dict) else None)
        if isinstance(observation, dict):
            with self._lock:
                self._observed_on[observation.get("id")] = observation.get("desktop_id")
        fields = {}
        if kind == "error" and isinstance(message.get("error"), dict):
            fields["code"] = message["error"].get("code")
        if kind == "launch_prepared":
            self._hand_over_launch()
        self._write("answer", kind=kind, request_id=message.get("request_id"), **fields)

    def _hand_over_launch(self):
        process, _, _ = struct.unpack("3i", self._client.getsockopt(
            socket.SOL_SOCKET, socket.SO_PEERCRED, struct.calcsize("3i")))
        try:
            attach_to_own_scope(process)
        except (OSError, subprocess.SubprocessError) as error:
            # The program still opens. It may outlast its desktop.
            self._write("launch_not_attached", process=process, reason=str(error))


def serve(listener, controller, record):
    # A fork keeps the connection's socket and the record open in the relay.
    processes = multiprocessing.get_context("fork")
    connection = 0
    while True:
        client, _ = listener.accept()
        connection += 1
        relay = Relay(client, controller, record, connection)
        processes.Process(target=relay.run, daemon=True).start()
        client.close()
        multiprocessing.active_children()  # Reaps those that have ended.


def listen(path):
    """A socket at `path` that only this user can connect to."""
    path = Path(path)
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    listener.bind(str(path))
    path.chmod(0o600)
    listener.listen()
    return listener


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--listen", type=Path, required=True, metavar="SOCKET",
                        help="the socket to make for Waldo's clients")
    parser.add_argument("--controller", type=Path, required=True, metavar="SOCKET",
                        help="the controller's own socket")
    parser.add_argument("--record", type=Path, required=True, metavar="FILE")
    options = parser.parse_args()
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
    listener = listen(options.listen)
    try:
        serve(listener, options.controller, Record(options.record))
    except KeyboardInterrupt:
        pass
    finally:
        options.listen.unlink(missing_ok=True)


if __name__ == "__main__":
    main()
