#!/usr/bin/env python3
"""Run an MCP server for a client as though the client could put no question.

    without_questions.py COMMAND [ARGUMENT...]

Passes the server's stdio through and leaves out of what the client says of
itself that it can show the person a question (`elicitation`), in the
handshake and on each request of the revision that has none. The server then
does as it would for an app that cannot ask, which for Waldo is to have the
agent ask in its conversation. Everything else goes through as it came.

answer_agent.py puts this in front of waldo-mcp for --in-conversation.
"""

import json
import subprocess
import sys

CAPABILITIES = "io.modelcontextprotocol/clientCapabilities"


def without_elicitation(line):
    """The client's message as the server is to read it."""
    if b"elicitation" not in line:
        return line
    try:
        message = json.loads(line)
    except ValueError:
        return line
    params = message.get("params") if isinstance(message, dict) else None
    if not isinstance(params, dict):
        return line
    meta = params.get("_meta")
    for holder, name in ((params, "capabilities"), (meta, CAPABILITIES)):
        if isinstance(holder, dict) and isinstance(holder.get(name), dict):
            holder[name].pop("elicitation", None)
    return json.dumps(message).encode() + b"\n"


def main():
    if len(sys.argv) < 2:
        print(__doc__, file=sys.stderr)
        return 2
    server = subprocess.Popen(sys.argv[1:], stdin=subprocess.PIPE)
    try:
        for line in sys.stdin.buffer:
            server.stdin.write(without_elicitation(line))
            server.stdin.flush()
        server.stdin.close()
    except BrokenPipeError:
        pass  # The server has ended, and its status says how.
    return server.wait()


if __name__ == "__main__":
    sys.exit(main())
