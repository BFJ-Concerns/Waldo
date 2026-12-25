#!/usr/bin/env python3
"""Stand up a disposable live desktop with a recorded Waldo controller.

    disposable_desktop.py --bin-dir target/debug --root DIR

A private desktop of one controller serves as the live desktop of a second,
so nothing here is the desktop, the clipboard, the settings or the installed
Waldo of whoever uses the machine. DIR must not exist yet. Keep its path short,
under about 40 characters, since sockets beneath it have a length limit.

Prints "ready" and stays until it is sent SIGTERM or SIGINT, so run it in the
background. It then ends everything it started, with every program opened on
the desktop, and leaves DIR, which holds the records. Killed with SIGKILL it
ends nothing: `pids` in DIR names what stayed.

In DIR:

  requests.jsonl   every request that reached the controller the agent uses
                   (record_requests.py says how to read it)
  as-agent         runs a program as the agent's: `DIR/as-agent waldo desktops`.
                   answer_agent.py starts each agent the same way
  desktop.env      what a program needs to open on the disposable live desktop,
                   and only such a program
  on-desktop       runs a program there: `DIR/on-desktop python3 window.py`
  xdisplay.env     DISPLAY and XAUTHORITY of the X server that desktop is drawn
                   on, which is its monitor and its physical keyboard and
                   pointer. person_at_work.py uses them
  *.log            what the two controllers and the recorder said

A program run as the agent's has the recorder for Waldo's controller, settings
of its own, so that a yes for good is kept under DIR/agent and nowhere else, and
`waldo` and `waldo-mcp` wrappers first on PATH that hold to both even where an
app starts them without its environment. It is given no desktop, and confine.py
keeps it from finding one: it reaches this one through Waldo or not at all.
`as-agent` hands on the other variables of whoever runs it, a login among them.
No program launched through Waldo has them: the controllers are given no login.

Needs what a private desktop of Waldo's needs: Niri, Xvfb, D-Bus, AT-SPI and a
running systemd user manager.
"""

import argparse
import json
import os
from pathlib import Path
import shlex
import signal
import subprocess
import sys
import time

from confine import confined

HERE = Path(__file__).resolve().parent
BINARIES = ("waldo", "waldod", "waldo-mcp")

# What could lead a program to the desktop or the session bus of whoever is
# running this. Every setting of Waldo's is dropped beside them.
FOREIGN = (
    "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "NIRI_SOCKET", "DISPLAY", "XAUTHORITY",
    "AT_SPI_BUS_ADDRESS", "DBUS_SESSION_BUS_ADDRESS",
)

# How the variables begin that can hold each agent's login.
LOGIN_VARIABLES = {
    "claude": ("ANTHROPIC_", "CLAUDE"),
    "codex": ("OPENAI_", "CODEX_"),
    "antigravity": ("GEMINI_", "GOOGLE_", "ANTIGRAVITY_", "AGY_"),
}


def without_logins(environment, agent=None):
    """The environment with no agent's login in it but that of `agent`."""
    others = tuple(prefix for name, prefixes in LOGIN_VARIABLES.items() if name != agent
                   for prefix in prefixes)
    return {name: value for name, value in environment.items() if not name.startswith(others)}


def without_foreign(environment):
    return {name: value for name, value in environment.items()
            if name not in FOREIGN and not name.startswith("WALDO_")}


def wait_for(ready, what, process=None, seconds=30):
    """Whatever `ready` gives once it gives something, within `seconds`."""
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if result := ready():
            return result
        if process is not None and process.poll() is not None:
            break
        time.sleep(0.05)
    raise RuntimeError(f"{what} did not become ready")


def write_env(path, variables):
    lines = [f"export {name}={shlex.quote(str(value))}" for name, value in variables.items()]
    path.write_text("\n".join(lines) + "\n")


def read_env(path):
    """The variables a file of `write_env`'s exports."""
    words = shlex.split(Path(path).read_text())
    return dict(word.split("=", 1) for word in words if "=" in word)


def write_wrapper(path, variables, command, unset=()):
    """A script that runs `command` with these variables and its arguments."""
    environment = [f"--unset={name}" for name in unset]
    environment += [f"{name}={value}" for name, value in variables.items()]
    path.write_text(f'#!/bin/sh\nexec {shlex.join(["env", *environment, *command])} "$@"\n')
    path.chmod(0o755)


class DisposableDesktop:
    """The desktop, for as long as a `with` block lasts."""

    def __init__(self, bin_dir, root):
        self.bin_dir = Path(bin_dir).resolve()
        self.root = Path(root).resolve()
        self._processes = []

    def __enter__(self):
        for name in BINARIES:
            if not os.access(self.bin_dir / name, os.X_OK):
                raise RuntimeError(f"no {name} in {self.bin_dir}: build Waldo first")
        self.root.mkdir(mode=0o700)
        try:
            self._start()
        except BaseException:
            self.end()
            raise
        return self

    def __exit__(self, *_):
        self.end()

    def _start(self):
        # Left unset, the bus of whoever runs this would be found beside their
        # runtime directory, and their accessibility service through it. The
        # directory itself is needed to reach the systemd user manager.
        host = self._controller("host", {
            "DBUS_SESSION_BUS_ADDRESS": f"unix:path={self.root / 'host' / 'no-session-bus'}"})
        waldo = [str(self.bin_dir / "waldo"), "--socket", str(host)]
        started = json.loads(self._run_on_host([*waldo, "--desktop", "private", "query"]))
        launch = [*waldo, "launch", started["result"]["desktop_id"], "--"]
        inside = dict(entry.split("=", 1)
                      for entry in self._run_on_host([*launch, "env", "-0"]).split("\0") if entry)
        self.desktop_environment = {
            name: inside[name]
            for name in ("WAYLAND_DISPLAY", "NIRI_SOCKET", "DBUS_SESSION_BUS_ADDRESS")}
        write_env(self.root / "desktop.env", self.desktop_environment)
        write_wrapper(self.root / "on-desktop", self._directories("host"), launch)
        # The compositor's runtime directory also holds what reaches the X
        # server it is drawn on.
        runtime = Path(inside["WAYLAND_DISPLAY"]).parent
        self.x_environment = {
            "DISPLAY": ":" + (runtime / "scope-output").read_text().strip(),
            "XAUTHORITY": str(runtime / "Xauthority"),
        }
        write_env(self.root / "xdisplay.env", self.x_environment)

        controller = self._controller("journey", self.desktop_environment)
        listening = self.root / "agent" / "controller.sock"
        self._spawn("recorder", [
            sys.executable, HERE / "record_requests.py", "--listen", listening,
            "--controller", controller, "--record", self.root / "requests.jsonl",
        ], without_logins(without_foreign(os.environ)))
        wait_for(listening.is_socket, "the recorder", self._processes[-1])

        own = {"WALDO_SOCKET_PATH": str(listening), **self._directories("agent")}
        agent = self.root / "agent"
        for directory in ("runtime", "bin", "home"):
            (agent / directory).mkdir(mode=0o700)
        for name in ("waldo", "waldo-mcp"):
            write_wrapper(agent / "bin" / name, own, [str(self.bin_dir / name)])
        self.agent_environment = {
            **own,
            "XDG_RUNTIME_DIR": str(agent / "runtime"),
            "PATH": f"{agent / 'bin'}:{os.environ['PATH']}",
        }
        write_env(agent / "env", self.agent_environment)
        write_wrapper(
            self.root / "as-agent", {**self.agent_environment, "HOME": str(agent / "home")},
            confined(self.root, []), unset=FOREIGN)

    def _directories(self, name):
        return {variable: str(self.root / name / child) for variable, child in (
            ("XDG_CONFIG_HOME", "config"), ("XDG_STATE_HOME", "state"), ("XDG_DATA_HOME", "data"))}

    def _environment(self, name):
        # A program an agent launches is given what its controller has.
        return {**without_logins(without_foreign(os.environ)), **self._directories(name)}

    def _run_on_host(self, command):
        done = subprocess.run(command, env=self._environment("host"), capture_output=True,
                              text=True, timeout=60)
        if done.returncode != 0:
            raise RuntimeError(f"the desktop did not start: {(done.stderr or done.stdout).strip()}")
        return done.stdout

    def _controller(self, name, desktop):
        directory = self.root / name
        directory.mkdir(mode=0o700)
        socket = directory / "controller.sock"
        self._spawn(name, [self.bin_dir / "waldod", "--socket", socket],
                    {**self._environment(name), **desktop})
        try:
            wait_for(socket.is_socket, f"the {name} controller", self._processes[-1])
        except RuntimeError as error:
            raise RuntimeError(
                f"{error}: {(self.root / f'{name}.log').read_text().strip()}") from None
        return socket

    def _spawn(self, name, command, environment):
        with open(self.root / f"{name}.log", "w") as log:
            process = subprocess.Popen(
                [str(part) for part in command], env=environment, stdin=subprocess.DEVNULL,
                stdout=log, stderr=log, start_new_session=True)
        self._processes.append(process)
        with open(self.root / "pids", "a") as pids:
            pids.write(f"{process.pid} {name}\n")

    def end(self):
        """End the recorder, then the agent's controller, then its desktop.

        A controller sent SIGTERM ends its private desktops with everything
        launched on them, and gives back their X displays.
        """
        for process in reversed(self._processes):
            process.terminate()
            try:
                process.wait(timeout=30)
            except subprocess.TimeoutExpired:
                print(f"killing {process.args[0]}, which did not end", file=sys.stderr)
                process.kill()
                process.wait()
        self._processes = []


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--bin-dir", type=Path, required=True,
                        help="where the waldo, waldod and waldo-mcp under test are")
    parser.add_argument("--root", type=Path, required=True, metavar="DIR")
    options = parser.parse_args()

    def stop(*_):
        raise KeyboardInterrupt

    signal.signal(signal.SIGTERM, stop)
    try:
        with DisposableDesktop(options.bin_dir, options.root):
            print("ready", flush=True)
            while True:
                signal.pause()
    except KeyboardInterrupt:
        return 0
    except (OSError, RuntimeError, subprocess.SubprocessError) as error:
        print(f"disposable_desktop: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
