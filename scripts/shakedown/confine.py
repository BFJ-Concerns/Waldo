#!/usr/bin/env python3
"""Run a program where it cannot reach the session of whoever uses the machine.

    confine.py --root DIR [--writable FILE]... [--hide PATH]... -- COMMAND...

An agent has a shell, and one that looks for another way to a window finds the
real desktop's sockets however its environment was cleared. COMMAND and all it
starts are therefore kept from:

  - the user's runtime directory, with the session bus, the Wayland and
    accessibility sockets and the installed Waldo's controller in it
  - every X display there is as it starts. One a private desktop of the agent's
    opens later is not hidden
  - other programs' environments and memory, and signals to them
  - the user's browser profiles, keyrings, keys and Waldo settings. The rest of
    their home can be read and not changed, save each --writable file
  - each --hide file or directory, where it is there
  - the disposable live desktop's own sockets, under DIR/host, and the socket
    of the controller behind the recorder, so that what is done there goes
    through Waldo and is in its record

It is no defence against a program that sets out to get past it: the network is
open, and so is the rest of the file system. Needs bubblewrap (`bwrap`) and a
kernel with Landlock's scopes, 6.12 or later, and runs nothing without them.

DIR/as-agent, which disposable_desktop.py writes, runs a program this way with
the agent's environment.
"""

import argparse
import ctypes
import os
from pathlib import Path
import pwd
import sys

# What a person's home holds of their logins and settings, where it is there.
PRIVATE = (
    ".config", ".mozilla", ".ssh", ".gnupg", ".password-store", ".local/share/keyrings",
    ".local/share/waldo", ".local/state/waldo",
)

LANDLOCK_CREATE_RULESET, LANDLOCK_RESTRICT_SELF = 444, 446
LANDLOCK_CREATE_RULESET_VERSION = 1
SCOPE_ABSTRACT_UNIX_SOCKET, SCOPE_SIGNAL = 1, 2
PR_SET_NO_NEW_PRIVS = 38


class Ruleset(ctypes.Structure):
    _fields_ = [("access_fs", ctypes.c_uint64), ("access_net", ctypes.c_uint64),
                ("scoped", ctypes.c_uint64)]


def restrict_self():
    """Cut this process off from those outside it, for good.

    Being in a Landlock domain at all is what denies reading another process's
    environment; the scopes add signals and abstract sockets, which no file
    system boundary covers and by which an X display can also be reached.
    """
    libc = ctypes.CDLL(None, use_errno=True)

    def call(*arguments):
        result = libc.syscall(*arguments)
        if result < 0:
            raise OSError(ctypes.get_errno(), "Landlock cannot confine this program")
        return result

    if call(LANDLOCK_CREATE_RULESET, None, 0, LANDLOCK_CREATE_RULESET_VERSION) < 6:
        raise OSError("this kernel's Landlock has no scopes: 6.12 or later is needed")
    ruleset = Ruleset(0, 0, SCOPE_ABSTRACT_UNIX_SOCKET | SCOPE_SIGNAL)
    descriptor = call(
        LANDLOCK_CREATE_RULESET, ctypes.byref(ruleset), ctypes.sizeof(ruleset), 0)
    libc.prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0)
    call(LANDLOCK_RESTRICT_SELF, descriptor, 0)
    os.close(descriptor)


def covers(paths):
    """What puts something empty over each of these that is there."""
    arguments = []
    for path in paths:
        if path.is_dir():
            arguments += ["--tmpfs", path]
        elif path.exists():
            arguments += ["--ro-bind", "/dev/null", path]
    return arguments


def mounts(root, writable, hidden=()):
    """The file system the program sees, as arguments of bwrap."""
    arguments = ["--bind", "/", "/", "--dev-bind", "/dev", "/dev"]
    runtime = Path(f"/run/user/{os.getuid()}")
    if runtime.is_dir():
        arguments += ["--tmpfs", runtime]
    for home in {Path(pwd.getpwuid(os.getuid()).pw_dir).resolve(), Path.home().resolve()}:
        if not home.is_dir() or home.is_relative_to(root):
            continue
        arguments += ["--ro-bind", home, home]
        for name in PRIVATE:
            if (home / name).is_dir():
                arguments += ["--tmpfs", (home / name).resolve()]
    hidden = [path.resolve() for path in hidden]
    in_root = [path for path in hidden if path.is_relative_to(root)]
    arguments += covers(path for path in hidden if path not in in_root)
    displays = Path("/tmp/.X11-unix")
    arguments += ["--tmpfs", "/tmp"]
    if displays.is_dir():
        arguments += ["--bind", displays, displays]
        for display in displays.iterdir():
            arguments += ["--ro-bind", "/dev/null", display]
    # After what may hold it.
    arguments += ["--bind", root, root, "--tmpfs", root / "host",
                  "--ro-bind", "/dev/null", root / "journey" / "controller.sock", *covers(in_root)]
    for path in writable:
        path = path.resolve()
        arguments += ["--bind", path, path]
    return [str(argument) for argument in arguments]


def confined(root, command, writable=(), hidden=()):
    """The command line that runs `command` confined."""
    options = [part for path in writable for part in ("--writable", str(path))]
    options += [part for path in hidden for part in ("--hide", str(path))]
    return [sys.executable, str(Path(__file__).resolve()), "--root", str(root), *options, "--",
            *command]


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--root", type=Path, required=True, metavar="DIR")
    parser.add_argument("--writable", type=Path, action="append", default=[], metavar="FILE")
    parser.add_argument("--hide", type=Path, action="append", default=[], metavar="PATH")
    parser.add_argument("command", nargs="+")
    options = parser.parse_args()
    try:
        arguments = mounts(options.root.resolve(), options.writable, options.hide)
        restrict_self()
        os.execvp("bwrap", ["bwrap", *arguments, "--", *options.command])
    except OSError as error:
        print(f"confine: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
