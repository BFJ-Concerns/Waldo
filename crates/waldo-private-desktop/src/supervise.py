"""Own the desktop's processes and files until the controller closes its pipe."""

import os
from pathlib import Path
import re
import select
import shutil
import signal
import stat
import subprocess
import sys
import time


def x11_socket_is_bound(path):
    # Check the kernel table without connecting to a foreign listener.
    names = (os.fsencode(path), b"@" + os.fsencode(path))
    with open("/proc/net/unix", "rb") as sockets:
        for line in sockets:
            columns = line.rstrip(b"\n").split(None, 7)
            if len(columns) == 8 and columns[7] in names:
                return True
    return False


def remove_x11_files(root, pid, started):
    for lock in root.glob(".X*-lock"):
        match = re.fullmatch(r"\.X([0-9]+)-lock", lock.name)
        if match is None:
            continue
        try:
            info = lock.lstat()
            if (not stat.S_ISREG(info.st_mode) or info.st_uid != os.geteuid()
                    or info.st_mtime_ns < started):
                continue
            with os.fdopen(os.open(lock, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb") as file:
                opened = os.fstat(file.fileno())
                if (info.st_dev, info.st_ino) != (opened.st_dev, opened.st_ino):
                    continue
                if file.read(12) != f"{pid:10d}\n".encode():
                    continue
        except FileNotFoundError:
            continue
        except PermissionError:
            continue

        # Niri remains unreaped, so Xorg sees the PID in its lock as
        # occupied. Remove the socket before releasing that reservation.
        socket = root / ".X11-unix" / ("X" + match[1])
        if x11_socket_is_bound(socket):
            raise RuntimeError(f"the private X11 socket {socket} is still bound")
        try:
            info = socket.lstat()
        except FileNotFoundError:
            pass
        else:
            if not stat.S_ISSOCK(info.st_mode) or info.st_uid != os.geteuid():
                raise RuntimeError(f"unexpected file at private X11 socket {socket}")
            socket.unlink(missing_ok=True)
        lock.unlink(missing_ok=True)


def compositor_exit(process):
    # Keep the PID reserved until both X11 files have been dealt with.
    return os.waitid(os.P_PID, process.pid, os.WEXITED | os.WNOHANG | os.WNOWAIT)


def start_compositor(directory, scope, display, unset):
    config = directory / "niri.kdl"
    # Use a filesystem timestamp to account for filesystem clock precision.
    started = config.stat().st_mtime_ns
    environment = {key: value for key, value in os.environ.items() if key not in unset}
    environment.update(
        XDG_RUNTIME_DIR=str(directory),
        HOME=str(directory / "home"),
        DBUS_SESSION_BUS_ADDRESS="unix:runtime=yes",
        DISPLAY=f":{int(display)}",
        XAUTHORITY=str(directory / "Xauthority"),
        WINIT_UNIX_BACKEND="x11",
        WINIT_X11_SCALE_FACTOR="1",
    )
    # The child cannot launch Niri or fork until it joins the desktop's scope.
    with (directory / "niri.log").open("wb") as log:
        process = subprocess.Popen(
            ["sh", "-c", 'read -r ready && exec "$@"', "_", "niri", "--config", str(config)],
            stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=log, env=environment,
        )
    try:
        subprocess.run(
            ["busctl", "--user", "--timeout=5s", "call", "org.freedesktop.systemd1",
             "/org/freedesktop/systemd1", "org.freedesktop.systemd1.Manager",
             "AttachProcessesToUnit", "ssau", scope, "", "1", str(process.pid)],
            check=True, stdout=subprocess.DEVNULL,
        )
        with process.stdin:
            process.stdin.write(b"start\n")
    except BaseException:
        process.stdin.close()
        process.wait()
        raise
    return process, started


def stop_compositor(process):
    if compositor_exit(process) is None:
        # subprocess.send_signal calls poll(), which would reap a dead child.
        os.kill(process.pid, signal.SIGTERM)
        deadline = time.monotonic() + 2
        while compositor_exit(process) is None and time.monotonic() < deadline:
            time.sleep(0.025)


def close_desktop(directory, scope, first, compositor, x11_root=Path("/tmp")):
    errors = []

    def attempt(operation, *args, **kwargs):
        try:
            return operation(*args, **kwargs)
        except (OSError, RuntimeError, subprocess.SubprocessError) as error:
            errors.append(str(error))
            return None

    if compositor is not None:
        process, started = compositor
        # Niri needs Xvfb for orderly shutdown.
        attempt(stop_compositor, process)

    scope_stopped = first is None
    if first is not None:
        stopped = attempt(
            subprocess.run, ["systemctl", "--user", "stop", scope],
            stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True,
        )
        # An empty scope may have been unloaded after a failed start.
        if stopped is not None:
            scope_stopped = stopped.returncode in (0, 5)
            if scope_stopped:
                attempt(first.wait)
            else:
                detail = stopped.stderr.strip() or f"status {stopped.returncode}"
                errors.append(f"could not stop {scope}: {detail}")

    if compositor is not None:
        if attempt(compositor_exit, process) is None:
            attempt(os.kill, process.pid, signal.SIGKILL)
            attempt(os.waitid, os.P_PID, process.pid, os.WEXITED | os.WNOWAIT)
        if attempt(compositor_exit, process) is not None:
            attempt(remove_x11_files, x11_root, process.pid, started)
            attempt(process.wait)
    if scope_stopped:
        attempt(shutil.rmtree, directory)
    return errors


def supervise(directory, scope, unset, command, requests):
    first = compositor = None
    errors = []
    try:
        print("ready", flush=True)
        if requests.readline() == b"start\n":
            with (directory / "scope-output").open("wb") as output, (directory / "scope.log").open("wb") as log:
                first = subprocess.Popen(
                    ["systemd-run", "--user", "--scope", "--quiet", "--property=Delegate=yes",
                     "--property=TimeoutStopSec=5s", "--unit", scope, "sh", "-c",
                     'marker=$1; shift; : > "$marker" || exit 1; exec "$@"',
                     "_", str(directory / "scope-ready"), *command],
                    stdin=subprocess.DEVNULL, stdout=output, stderr=log,
                )
            # Wait for systemd to register the scope before attempting to
            # stop it, even if the controller has already gone away.
            while not (directory / "scope-ready").exists() and first.poll() is None:
                time.sleep(0.025)

            scope_exited = compositor_exited = False
            while True:
                if first.poll() is not None and not scope_exited:
                    (directory / "scope-exit").touch()
                    scope_exited = True
                if compositor is not None and not compositor_exited:
                    status = compositor_exit(compositor[0])
                    if status is not None:
                        detail = (
                            f"process exited with status {status.si_status}"
                            if status.si_code == os.CLD_EXITED
                            else f"process ended with signal {status.si_status}"
                        )
                        (directory / "niri-exit").write_text(detail)
                        compositor_exited = True
                if not select.select([requests], [], [], 0.1)[0]:
                    continue
                display = requests.readline()
                if not display:
                    break
                if compositor is None:
                    compositor = start_compositor(directory, scope, display, unset)
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        errors.append(str(error))
    finally:
        errors.extend(close_desktop(directory, scope, first, compositor))
    for error in errors:
        print(error, file=sys.stderr)
    return bool(errors)


if __name__ == "__main__":
    directory, scope, *arguments = sys.argv[1:]
    separator = arguments.index("--")
    unset, command = arguments[:separator], arguments[separator + 1:]
    os.umask(0o077)
    directory = Path(directory)
    directory.mkdir()
    # Keep select and readline on the same unbuffered pipe.
    with os.fdopen(0, "rb", buffering=0) as requests:
        sys.exit(supervise(directory, scope, unset, command, requests))
