#!/usr/bin/env python3
"""Run a program with none of the logins in this environment.

    without_logins.py COMMAND [ARGUMENT...]

A program opened through `waldo launch` has the environment of the shell that
launched it, an agent's or that of whoever stands the desktop up. The `waldo`
wrappers disposable_desktop.py writes go through this, so that no login gets
from there into a program on the disposable desktop.
"""

import os
import re
import sys

# How the variables begin that can hold each agent's login.
LOGIN_VARIABLES = {
    "claude": ("ANTHROPIC_", "CLAUDE"),
    "codex": ("OPENAI_", "CODEX_"),
    "antigravity": ("GEMINI_", "GOOGLE_", "ANTIGRAVITY_", "AGY_"),
}
# What names a login of any kind, as a variable or in a login file.
LOGIN_NAME = re.compile(r"token|key|secret|password|credential|headers", re.IGNORECASE)


def without_logins(environment, agent=None):
    """The environment with no login in it but that of `agent`."""
    own = LOGIN_VARIABLES.get(agent, ())
    others = tuple(prefix for prefixes in LOGIN_VARIABLES.values() for prefix in prefixes)
    return {name: value for name, value in environment.items()
            if name.startswith(own) or not (name.startswith(others) or LOGIN_NAME.search(name))}


def main():
    if len(sys.argv) < 2:
        print(__doc__, file=sys.stderr)
        return 2
    try:
        os.execvpe(sys.argv[1], sys.argv[1:], without_logins(os.environ))
    except OSError as error:
        print(f"without_logins: {sys.argv[1]}: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
