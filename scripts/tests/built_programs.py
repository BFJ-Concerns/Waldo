"""The programs of Waldo's that some tests run for real."""

from functools import cache
import json
from pathlib import Path
import subprocess

REPOSITORY = Path(__file__).resolve().parents[2]
PROGRAMS = {"waldo": "waldo-cli", "waldod": "waldo-service", "waldo-mcp": "waldo-mcp"}


@cache
def built_programs():
    """The path of each program, built if need be.

    Tests that use them run at the same time, and Cargo replaces a program in
    the target directory where it is asked for the same one with other features,
    which the set of packages in a command decides. So every test asks here, for
    all of them: the first to ask has them built, the rest wait for that, and
    after it nothing is replaced under a test that is running one.
    """
    command = ["cargo", "build", "--message-format=json-render-diagnostics"]
    for program, package in PROGRAMS.items():
        command += ["-p", package, "--bin", program]
    build = subprocess.run(command, cwd=REPOSITORY, check=True, stdout=subprocess.PIPE, text=True)
    programs = {}
    # Cargo reports the paths after resolving the workspace's target settings.
    for line in build.stdout.splitlines():
        message = json.loads(line)
        if message["reason"] == "compiler-artifact" and message["executable"]:
            programs[message["target"]["name"]] = Path(message["executable"])
    return programs
