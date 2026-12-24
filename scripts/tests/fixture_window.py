"""The virtual display and prerequisites the GTK fixture window tests share."""

import contextlib
import os
import select
import shutil
import subprocess
import sys


def require_fixture_window(test):
    if shutil.which("Xvfb") is None:
        reason = "missing on PATH: Xvfb"
    else:
        probe = subprocess.run(
            [sys.executable, "-c", "import gi; gi.require_version('Gtk', '4.0')"],
            capture_output=True, text=True, timeout=10,
        )
        if probe.returncode == 0:
            return
        reason = f"GTK 4 for Python is unavailable:\n{probe.stderr.strip()}"

    if os.environ.get("WALDO_GATE_REQUIRE_FIXTURE_WINDOWS") == "1":
        test.fail(reason)
    test.skipTest(reason)


@contextlib.contextmanager
def virtual_display():
    """Run an X server for the block, giving the DISPLAY that names it.

    The server claims a free display number itself and then says which, so
    any number can start at once. `xvfb-run -a` looks for a free one first,
    and two that look at the same moment take the same.
    """
    reader, writer = os.pipe()
    with open(reader, encoding="ascii") as number:
        try:
            server = subprocess.Popen(
                ["Xvfb", "-displayfd", str(writer), "-screen", "0", "1280x800x24",
                 "-nolisten", "tcp"],
                pass_fds=[writer], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )
        finally:
            os.close(writer)
        try:
            # The number ends in a newline; a server that exits closes the pipe.
            ready = select.select([number], [], [], 20)[0]
            display = number.readline().strip() if ready else ""
            if not display:
                raise RuntimeError("Xvfb did not name its display within 20 seconds")
            yield f":{display}"
        finally:
            server.terminate()
            server.wait(timeout=10)


def run_in_window(script, *arguments, accessibility, timeout):
    """Run a Python script that opens a GTK window, on a display of its own."""
    with virtual_display() as display:
        return subprocess.run(
            [sys.executable, str(script), *arguments],
            env={**os.environ, "DISPLAY": display, "GDK_BACKEND": "x11",
                 "GSK_RENDERER": "cairo", "GTK_A11Y": accessibility},
            capture_output=True, text=True, timeout=timeout,
        )
