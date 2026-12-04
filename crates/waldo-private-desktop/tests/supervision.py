"""Exercise X11 cleanup without requiring Niri or an X server."""

import os
from pathlib import Path
import runpy
import socket
import subprocess
import tempfile
import unittest
from unittest.mock import patch


SUPERVISOR = runpy.run_path(str(Path(__file__).resolve().parents[1] / "src/supervise.py"))
close_desktop = SUPERVISOR["close_desktop"]
remove_x11_files = SUPERVISOR["remove_x11_files"]


class DisplayCleanup(unittest.TestCase):
    def setUp(self):
        root = tempfile.TemporaryDirectory(prefix="wxc-")
        self.addCleanup(root.cleanup)
        self.root = Path(root.name)
        self.directory = self.root / "runtime"
        self.directory.mkdir()
        (self.root / ".X11-unix").mkdir()
        self.compositor = subprocess.Popen(["sh", "-c", "exit 0"])
        self.addCleanup(self.compositor.wait)
        os.waitid(os.P_PID, self.compositor.pid, os.WEXITED | os.WNOWAIT)

    def display(self, number, pid):
        lock = self.root / f".X{number}-lock"
        lock.write_bytes(f"{pid:10d}\n".encode())
        path = self.root / ".X11-unix" / f"X{number}"
        listener = socket.socket(socket.AF_UNIX)
        self.addCleanup(listener.close)
        listener.bind(str(path))
        return lock, path, listener

    def test_releases_own_display_even_if_runtime_removal_fails(self):
        lock, path, listener = self.display(2, self.compositor.pid)
        listener.close()
        other_lock, other_path, _ = self.display(3, os.getpid())

        def remove_while_pid_is_reserved(*args):
            os.kill(self.compositor.pid, 0)
            remove_x11_files(*args)

        with patch.dict(close_desktop.__globals__, remove_x11_files=remove_while_pid_is_reserved):
            with patch("shutil.rmtree", side_effect=PermissionError("fixture directory cannot be removed")):
                errors = close_desktop(self.directory, "", None, (self.compositor, 0), self.root)
        self.assertEqual(errors, ["fixture directory cannot be removed"])
        self.assertTrue(self.directory.exists())
        self.assertFalse(lock.exists())
        self.assertFalse(path.exists())
        self.assertTrue(other_lock.exists())
        self.assertTrue(other_path.exists())
        self.assertEqual(self.compositor.returncode, 0)

    def test_leaves_a_bound_socket_alone_even_if_its_lock_names_the_dead_compositor(self):
        lock, path, listener = self.display(2, self.compositor.pid)
        with self.assertRaisesRegex(RuntimeError, "still bound"):
            remove_x11_files(self.root, self.compositor.pid, 0)
        self.assertTrue(lock.exists())
        self.assertTrue(path.exists())
        listener.close()
        remove_x11_files(self.root, self.compositor.pid, lock.stat().st_mtime_ns + 1)
        self.assertTrue(lock.exists(), "the lock predates the compositor")
        remove_x11_files(self.root, self.compositor.pid, 0)
        self.assertFalse(lock.exists())
        self.assertFalse(path.exists())


if __name__ == "__main__":
    unittest.main()
