"""Prerequisites shared by the GTK fixture window tests."""

import os
import shutil
import subprocess
import sys


def require_fixture_window(test):
    missing = [name for name in ("Xvfb", "xvfb-run", "xauth") if shutil.which(name) is None]
    if missing:
        reason = "missing on PATH: " + ", ".join(missing)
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
