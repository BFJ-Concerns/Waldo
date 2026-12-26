#!/usr/bin/env python3
"""Exercise installer resolution, generated artefacts and proof judgement
without installing.

The installer's steps are sourced into a private environment and run one at
a time; nothing here registers a plugin, starts the user service or runs an
agent. The readiness cases build the real programs with Cargo when needed.
Use --binaries to supply an explicit debug binary directory. The successful
readiness case needs a live Niri session.
"""

import argparse
import json
import os
from pathlib import Path
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest
import zlib

# The files beside this one, however unittest was given it.
sys.path.insert(0, str(Path(__file__).resolve().parent))
from built_programs import built_programs

REPO = Path(__file__).resolve().parents[2]
BINARIES = None
# Resolved once so a case may hand the installer a PATH of stub commands.
BASH = shutil.which("bash")
SESSION = all(os.environ.get(name) for name in ("XDG_RUNTIME_DIR", "WAYLAND_DISPLAY", "NIRI_SOCKET"))

OBSERVE_TOOL = "mcp__plugin_waldo_waldo__observe"
QUERY_TOOL = "mcp__plugin_waldo_waldo__query"


def readiness_binaries():
    if BINARIES is not None:
        return {name: BINARIES / name for name in ("waldo", "waldod")}
    return built_programs()


def init_event(plugin_source, plugin_path, server_status="connected", version="0.1.0"):
    return {"type": "system", "subtype": "init",
            "plugins": [{"name": "waldo", "source": plugin_source, "path": plugin_path, "version": version}],
            "mcp_servers": [{"name": "plugin:waldo:waldo", "status": server_status, "source": "plugin"}],
            "tools": [QUERY_TOOL, OBSERVE_TOOL]}


def tool_use(tool_id, name):
    return {"type": "assistant", "message": {"role": "assistant", "content": [
        {"type": "tool_use", "id": tool_id, "name": name, "input": {}}]}}


def tool_result(tool_id, content, structured=None):
    """A tool result as Claude Code streams it: the content blocks under the
    message and, beside it, the raw result with its structured content."""
    result = {"content": content}
    if structured is not None:
        result["structuredContent"] = structured
    return {"type": "user", "message": {"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": tool_id, "content": content}]},
        "tool_use_result": result}


def image_block(data="UklGRg=="):
    return {"type": "image", "source": {"type": "base64", "media_type": "image/webp", "data": data}}


# The private desktop the installer starts for its proofs, and the
# person's own, which no agent's turn may look at.
PROOF_DESKTOP_ID = "rampant-badger"
LIVE_DESKTOP_ID = "calm-heron"
OTHER_DESKTOP_ID = "quiet-otter"
# The form desktop identifiers took before they were codes of words.
NUMERIC_DESKTOP_ID = 4921572089646227


def observation(delivered, desktop_id=PROOF_DESKTOP_ID):
    observed = {"id": 1, "image": {"delivered_as_content": delivered}}
    if desktop_id is not None:
        observed["desktop_id"] = desktop_id
    return {"type": "observed", "observation": observed}


def result_event(text):
    return {"type": "result", "subtype": "success", "is_error": False, "result": text}


def png_bytes(width=4, height=2):
    """A complete PNG of a red image, as an Observe screenshot would be."""
    def chunk(kind, data):
        return (len(data).to_bytes(4, "big") + kind + data
                + (zlib.crc32(kind + data) & 0xFFFFFFFF).to_bytes(4, "big"))
    header = width.to_bytes(4, "big") + height.to_bytes(4, "big") + bytes((8, 2, 0, 0, 0))
    rows = b"".join(b"\x00" + b"\xff\x00\x00" * width for _ in range(height))
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header) + chunk(b"IDAT", zlib.compress(rows))
            + chunk(b"IEND", b""))


PNG_BYTES = png_bytes()
# A complete lossless WebP of one red pixel.
WEBP_BYTES = bytes.fromhex("524946461c000000574542505650384c0f0000002f000000000710fd8ffe0722a2ff0100")


def agy_tool_step(index, tool, output, state="DONE"):
    """A tool step as the Antigravity CLI streams it."""
    info = {"name": "call_mcp_tool",
            "parameters": {"Arguments": {}, "ServerName": "waldo_waldo", "ToolName": tool}}
    if output is not None:
        info["output"] = output
    return {"event": "step_update", "step_update": {
        "conversation_id": "c", "step_index": index, "state": state, "step_type": "tool",
        "tool_name": "call_mcp_tool", "tool_info": info}}


def agy_observe_output(media, delivered=True, desktop_id=PROOF_DESKTOP_ID):
    """Observe's text as the CLI records it: the structured result, then a
    line naming the file the image was saved to."""
    text = json.dumps(observation(delivered, desktop_id))
    if media is not None:
        text += f"\n[Resource offloaded to file://{media}]"
    return text


def agy_result(text):
    return {"event": "result", "result": {"conversation_id": "c", "status": "SUCCESS", "response": text}}


# What an agent does with the installer's prompt: the desktop its Observe
# request names, or nothing where Query is sent to another. The agents below
# look where the prompt sends them, so one that named the person's own desktop
# would fail their proofs.
PROMPT_READER = '''import json, os

def prompted_desktop(prompt):
    requests = [json.loads(line) for line in prompt.splitlines() if line.strip().startswith("{")]
    observe = next(request["desktop"] for request in requests if "source" in request)
    query = next(request["desktop"] for request in requests if "include_windows" in request)
    if query != observe:
        return None
    return observe["desktop_id"] if observe["type"] == "existing" else os.environ["LIVE_DESKTOP_ID"]
'''


# The Antigravity CLI as the entry point drives it: --version, plugin install
# of a directory into $HOME/.gemini/config/plugins, plugin list --json, and a
# print-mode turn whose Observe image is saved beside its conversation. The
# turn is refused unless it is asked for stream-json, a sandboxed terminal and
# settings that allow Query and Observe and deny Act and Stop. FAIL_PROBE=agy
# fails --version; agy-proof makes the turn observe another desktop. Every
# invocation is logged to $ENTRY/calls.
AGY_STUB = '''import json, os, pathlib, shutil, sys
from prompt_reader import prompted_desktop
args = sys.argv[1:]
with open(pathlib.Path(os.environ["ENTRY"]) / "calls", "a") as log:
    print("agy " + " ".join(args[:2] if args[:1] == ["plugin"] else args[:1]), file=log)
home = pathlib.Path(os.environ["HOME"]) / ".gemini"
installed = home / "config/plugins/waldo"
probe = os.environ.get("FAIL_PROBE")
if args == ["--version"]:
    sys.exit(45) if probe == "agy" else print("fixture-agy")
elif args[:2] == ["plugin", "install"]:
    shutil.rmtree(installed, ignore_errors=True)
    shutil.copytree(args[2], installed)
elif args[:2] == ["plugin", "list"]:
    if not installed.exists():
        sys.exit(print("[]"))
    manifest = json.loads((installed / ".antigravity-plugin/plugin.json").read_text())
    print(json.dumps([{"name": "waldo", "enabled": True, "version": manifest["version"],
                       "source": "antigravity", "path": str(installed)}]))
elif args == ["plugin", "uninstall", "waldo"]:
    shutil.rmtree(installed)
elif args[0] == "-p":
    if probe == "claude-fails-agy-waits":
        (pathlib.Path(os.environ["ENTRY"]) / "turn").write_text(str(os.getpid()))
        os.execlp("sleep", "sleep", "50")
    def value(flag):
        return args[args.index(flag) + 1] if flag in args[:-1] else None
    settings = json.loads(value("--settings") or "{}").get("permissions", {})
    if (value("--output-format") != "stream-json" or "--sandbox" not in args
            or not {"mcp(waldo_waldo/query)", "mcp(waldo_waldo/observe)"} <= set(settings.get("allow", []))
            or not {"mcp(waldo_waldo/act)", "mcp(waldo_waldo/stop)"} <= set(settings.get("deny", []))):
        sys.exit(65)
    if probe == "signed-out":
        print(json.dumps({"event": "result", "result": {
            "status": "ERROR", "response": "", "error": "authentication failed or timed out"}}))
        sys.exit(1)
    media = home / "antigravity-cli/brain/c/media_0.webp"
    media.parent.mkdir(parents=True, exist_ok=True)
    media.write_bytes(bytes.fromhex("WEBP_HEX"))
    desktop = "quiet-otter" if probe == "agy-proof" else prompted_desktop(args[1])
    observed = {"type": "observed", "observation": {"id": 1, "desktop_id": desktop,
                                                     "image": {"delivered_as_content": True}}}
    for event in (
        {"event": "step_update", "step_update": {"step_index": 3, "state": "DONE", "step_type": "tool",
            "tool_info": {"name": "call_mcp_tool", "output": json.dumps(observed)
                          + "\\n[Resource offloaded to file://" + str(media) + "]",
                          "parameters": {"ServerName": "waldo_waldo", "ToolName": "observe"}}}},
        {"event": "result", "result": {"status": "SUCCESS", "response": "MCP_IMAGE_PROOF_OK"}},
    ):
        print(json.dumps(event))
else:
    sys.exit(64)
'''.replace("WEBP_HEX", WEBP_BYTES.hex())


# The Codex CLI as the entry point drives it: --version, plugin add of the
# waldo entry in the personal marketplace into $CODEX_HOME's plugin cache, and
# an exec turn, refused unless it asks for JSON events in a read-only sandbox.
# FAIL_PROBE=codex fails --version; codex-turn fails the turn itself. Every
# invocation is logged to $ENTRY/calls.
CODEX_STUB = '''import json, os, pathlib, shutil, signal, subprocess, sys
from prompt_reader import prompted_desktop
args = sys.argv[1:]
with open(pathlib.Path(os.environ["ENTRY"]) / "calls", "a") as log:
    print("codex " + " ".join(args[:2] if args[:1] == ["plugin"] else args[:1]), file=log)
probe = os.environ.get("FAIL_PROBE")
home = pathlib.Path(os.environ["HOME"])
if args == ["--version"]:
    sys.exit(46) if probe == "codex" else print("fixture-codex")
elif args[:3] == ["plugin", "marketplace", "add"]:
    (pathlib.Path(os.environ["CODEX_HOME"]) / "marketplace-root").write_text(args[3])
elif args[:2] == ["plugin", "add"]:
    name = args[2].split("@", 1)[1]
    registered = pathlib.Path(os.environ["CODEX_HOME"]) / "marketplace-root"
    root = pathlib.Path(registered.read_text()) if registered.exists() else home
    marketplace = json.loads((root / ".agents/plugins/marketplace.json").read_text())
    assert marketplace["name"] == name
    entry = next(plugin for plugin in marketplace["plugins"] if plugin["name"] == "waldo")
    source = pathlib.Path(entry["source"]["path"])
    source = root / source
    version = json.loads((source / ".codex-plugin/plugin.json").read_text())["version"]
    cached = pathlib.Path(os.environ["CODEX_HOME"]) / "plugins/cache" / name / "waldo" / version
    shutil.rmtree(cached, ignore_errors=True)
    shutil.copytree(source, cached)
elif args == ["plugin", "marketplace", "list", "--json"]:
    registered = pathlib.Path(os.environ["CODEX_HOME"]) / "marketplace-root"
    root = pathlib.Path(registered.read_text()) if registered.exists() else home
    manifest = root / ".agents/plugins/marketplace.json"
    print(json.dumps({"marketplaces": [
        {"name": json.loads(manifest.read_text())["name"], "root": str(root)}] if manifest.exists() else []}))
elif args == ["plugin", "list", "--json"]:
    cached = (pathlib.Path(os.environ["CODEX_HOME"]) / "plugins/cache").glob("*/waldo")
    print(json.dumps({"installed": [{"pluginId": "waldo@" + path.parent.name} for path in cached]}))
elif args[:2] == ["plugin", "remove"]:
    shutil.rmtree(pathlib.Path(os.environ["CODEX_HOME"]) / "plugins/cache" / args[2].split("@", 1)[1])
elif args[:3] == ["plugin", "marketplace", "remove"]:
    (pathlib.Path(os.environ["CODEX_HOME"]) / "marketplace-root").unlink()
elif args[0] == "exec":
    if probe in ("codex-timeout", "codex-path-timeout"):
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        signal.pause()
    if probe == "signed-out":
        print("Reading additional input from stdin.\\nError: Not logged in. Run `codex login`.", file=sys.stderr)
        sys.exit(1)
    if probe == "codex-exit-124":
        print("timeout: sending signal TERM to command fixture", file=sys.stderr)
        sys.exit(124)
    if probe == "codex-killed":
        subprocess.Popen(["/bin/sh", "-c", 'kill -KILL "$1"', "_", str(os.getpid())])
        signal.pause()
    if ("WALDO_SOCKET_PATH" in os.environ or "WALDO_MODEL_IMAGE_MAX_EDGE" in os.environ
            or probe == "codex-turn" or "--json" not in args or args[args.index("--sandbox") + 1] != "read-only"):
        sys.exit(1)
    manifests = list((pathlib.Path(os.environ["CODEX_HOME"]) / "plugins/cache").glob("*/waldo/*/.mcp.json"))
    server = json.loads(manifests[0].read_text())["mcpServers"]["waldo"]
    subprocess.run([server["command"]], env=os.environ | server.get("env", {}), check=True)
    observed = {"type": "observed", "observation": {"id": 1, "desktop_id": prompted_desktop(args[-1]),
                                                     "image": {"delivered_as_content": True}}}
    for item in (
        {"type": "mcp_tool_call", "server": "waldo", "tool": "observe", "result": {
            "content": [{"type": "image", "mimeType": "image/webp", "data": "UklGRg=="}],
            "structuredContent": observed}},
        {"type": "agent_message", "text": "MCP_IMAGE_PROOF_OK"},
    ):
        print(json.dumps({"type": "item.completed", "item": item}))
else:
    sys.exit(64)
'''


# Claude Code's plugin commands as the entry points drive them, over a file of
# registered marketplaces and one of installed plugins in $HOME. FAIL_PROBE
# claude-uninstall refuses to let a plugin go.
CLAUDE_PLUGIN_STUB = '''import json, os, pathlib, sys
args = sys.argv[2:]
state = pathlib.Path(os.environ.get("CLAUDE_CONFIG_DIR") or os.environ["HOME"]) / ".claude-fixture.json"
held = json.loads(state.read_text()) if state.exists() else {"marketplaces": {}, "plugins": []}
if args == ["marketplace", "list", "--json"]:
    print(json.dumps([{"name": name, "installLocation": root} for name, root in held["marketplaces"].items()]))
elif args == ["list", "--json"]:
    print(json.dumps([{"id": plugin, "scope": "user"} for plugin in held["plugins"]]))
elif args[:2] == ["marketplace", "add"]:
    manifest = json.loads((pathlib.Path(args[2]) / ".claude-plugin/marketplace.json").read_text())
    held["marketplaces"][manifest["name"]] = args[2]
elif args[:2] == ["marketplace", "remove"]:
    del held["marketplaces"][args[2]]
elif args[0] == "install":
    held["plugins"] = sorted({*held["plugins"], args[1]})
elif args[0] == "uninstall":
    if os.environ.get("FAIL_PROBE") == "claude-uninstall":
        sys.exit(1)
    held["plugins"].remove(args[-1])
elif args[0] != "update" and args[:2] != ["marketplace", "update"]:
    sys.exit(64)
state.write_text(json.dumps(held))
'''


# The MCP server as the entry point drives it where no supported agent is
# present. It keeps the environment it was given, logs each tool call to the
# entry's calls, and serves a tool only once the handshake is complete. It
# reads nothing else from its environment, since the installer passes it only
# what a client would. PROBE is the rehearsal's failure: mcp-dies ends it at
# its first request, mcp-refuses fails Observe or Stop, and mcp-elsewhere
# observes another desktop.
MCP_STUB = '''#!/usr/bin/env python3
import json, os, pathlib, sys
entry = pathlib.Path(ENTRY)
(entry / "mcp-environment").write_text(json.dumps(dict(os.environ)))
ready = False
for line in sys.stdin:
    request = json.loads(line)
    if PROBE == "mcp-dies":
        sys.exit(1)
    if request["method"] == "notifications/initialized":
        ready = True
        continue
    if request["method"] == "initialize":
        result = {"protocolVersion": request["params"]["protocolVersion"]}
    else:
        assert ready and request["method"] == "tools/call"
        tool, arguments = request["params"]["name"], request["params"]["arguments"]
        with open(entry / "calls", "a") as log:
            print("mcp " + tool, file=log)
        content = []
        if tool != "stop":
            assert arguments["desktop"] == {"type": "existing", "desktop_id": DESKTOP}
        if PROBE == "mcp-refuses" and tool != "query":
            structured = {"type": "error", "error": {"message": "the desktop backend failed"}}
        elif tool == "stop":
            structured = {"type": "stopped", "result": {"released_sessions": []}}
        elif tool == "query":
            structured = {"type": "queried", "result": {"desktop_id": DESKTOP, "outputs": [{"id": "winit"}]}}
        else:
            assert arguments["source"] == {"type": "output", "output_id": "winit"}
            content = [{"type": "image", "mimeType": "image/webp", "data": "UklGRg=="}]
            structured = {"type": "observed", "observation": {
                "desktop_id": "quiet-otter" if PROBE == "mcp-elsewhere" else DESKTOP,
                "image": {"delivered_as_content": True}}}
        result = {"content": content, "structuredContent": structured}
        if structured["type"] == "error":
            result["isError"] = True
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
'''


class InstallerTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory(prefix="waldo-installer-case-")
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.env = {key: value for key, value in os.environ.items()
                    if not key.startswith("WALDO_") and key not in
                    ("CARGO_HOME", "CARGO_INSTALL_ROOT", "CLAUDE_CONFIG_DIR", "CODEX_HOME",
                     "DBUS_SESSION_BUS_ADDRESS", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME")}
        self.env.update(HOME=str(self.root / "home"),
                        XDG_RUNTIME_DIR=str(self.root / "runtime"),
                        TMPDIR=str(self.root))
        # Preserve access to the session's Wayland socket while redirecting
        # the controller default to a private runtime directory.
        if self.env.get("WAYLAND_DISPLAY") and os.environ.get("XDG_RUNTIME_DIR"):
            self.env["WAYLAND_DISPLAY"] = str(Path(os.environ["XDG_RUNTIME_DIR"]) / self.env["WAYLAND_DISPLAY"])
        Path(self.env["HOME"]).mkdir()
        Path(self.env["XDG_RUNTIME_DIR"]).mkdir(mode=0o700)

    def steps(self, script, **environment):
        # Old installers execute on source: never source one and risk an install.
        if "# Installation entry point." not in (REPO / "install-local").read_text():
            raise RuntimeError("installer lacks safe sourcing; use mutation fallback")
        result = subprocess.run(
            [BASH, "-c", f"source {shlex.quote(str(REPO / 'install-local'))}\n{script}"],
            env=self.env | environment, text=True, capture_output=True, timeout=60)
        return result

    def successful_steps(self, script, **environment):
        result = self.steps(script, **environment)
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout

    def rehearsal_entry(self, failure="", runtime=None, socket_parent=None, service_file=None, profile_file=None,
                        agents=("claude",), arguments=(), canonical=False, settings=None, managed_unit=None,
                        interrupt=False):
        """Run the real entry point; external builds and agent turns are isolated.

        No rehearsal step reaches the desktop session, so the entry point's
        session check is given stand-in paths and the cases run without one.
        Only the named agents' commands are on PATH; FAIL_PROBE names a
        probe to fail, an agent's own included. A setting of None is taken
        out of the environment. With interrupt, Ctrl+C is pressed once the
        step that a probe such as claude-waits has stay there has begun.
        """
        root = self.root / "entry"
        if root.exists():
            shutil.rmtree(root)
        root.mkdir()
        if managed_unit is not None:
            (root / "unit").write_text(str(managed_unit))
        commands = root / "commands"
        commands.mkdir(exist_ok=True)
        for name in ("bash", "python3", "jq", "realpath", "rsync", "id",
                     "dirname", "basename", "mktemp", "chmod", "rm", "rmdir",
                     "stat", "cut", "date", "cmp", "diff", "ls", "env", "sleep", "ln", "od", "head", "tr", "mv",
                     "grep", "sort", "find", "cat", "tail"):
            (commands / name).symlink_to(shutil.which(name))
        daemon = root / "daemon"
        # It leaves the directory of its private desktops behind, as waldod does.
        daemon.write_text("#!/usr/bin/env python3\nimport os, pathlib, signal\n"
                          "(pathlib.Path(os.environ['WALDO_SOCKET_PATH']).parent / 'desktops').mkdir(exist_ok=True)\n"
                          "signal.signal(signal.SIGTERM, lambda *_: exit(0))\nsignal.pause()\n")
        daemon.chmod(0o755)
        query = root / "query"
        live = {"id": LIVE_DESKTOP_ID, "kind": "live"}
        queried = {"type": "queried", "result": {
            "desktop_id": LIVE_DESKTOP_ID, "outputs": [{"name": "fixture"}],
            "desktops": [live],
            "capabilities": {
                name: {"available": True, "version": "1", "limitation": None}
                for name in ("niri_ipc", "screencopy", "virtual_pointer", "virtual_keyboard",
                             "clipboard", "accessibility", "x11", "private_desktop")
            } | {"driving_indicator": {"available": False, "version": None, "limitation": "not implemented"}},
        }}
        if failure == "private-missing":
            queried["result"]["capabilities"]["private_desktop"] = {
                "available": False, "version": None, "limitation": "Xvfb is not on PATH"}
        started = {"type": "desktop_started", "result": {"desktop_id": PROOF_DESKTOP_ID}}
        answered = {"type": "queried", "result": {
            "desktop_id": PROOF_DESKTOP_ID, "outputs": [{"name": "winit"}],
            "desktops": [live, {"id": PROOF_DESKTOP_ID, "kind": "private"}]}}
        refused = {"type": "error", "error": {"code": "backend_failure", "message": "the compositor exited"}}
        unclean = {"type": "desktop_ended", "result": {
            "desktop_id": PROOF_DESKTOP_ID, "cleanup_limitation": "a process is left"}}
        # The CLI as the entry point drives it. It logs the private desktop's
        # start and end among the agents' calls.
        query.write_text(
            '#!/bin/bash\n'
            'case "$*" in\n'
            f'  "--desktop live query") echo {shlex.quote(json.dumps(queried))};;\n'
            '  "send -") [[ "$(jq -c .type)" == \'"start_desktop"\' ]] || exit 64\n'
            '    echo "waldo start" >> "$ENTRY/calls"\n'
            f'    if [[ "$FAIL_PROBE" == private-start ]]; then echo {shlex.quote(json.dumps(refused))}; exit 1; fi\n'
            f'    echo {shlex.quote(json.dumps(started))};;\n'
            f'  "--desktop {PROOF_DESKTOP_ID} query")\n'
            f'    if [[ "$FAIL_PROBE" == private-query ]]; then echo {shlex.quote(json.dumps(refused))}; exit 1; fi\n'
            f'    echo {shlex.quote(json.dumps(answered))};;\n'
            f'  "end-desktop {PROOF_DESKTOP_ID}") echo "waldo end" >> "$ENTRY/calls"\n'
            '    if [[ "$FAIL_PROBE" == private-gone ]]; then echo "controller socket I/O failed" >&2; exit 1; fi\n'
            f'    if [[ "$FAIL_PROBE" == private-end ]]; then echo {shlex.quote(json.dumps(unclean))}; exit 1; fi;;\n'
            '  *) exit 64;;\n'
            'esac\n')
        query.chmod(0o755)
        real_git, real_sha = shutil.which("git"), shutil.which("sha256sum")
        installer = commands / "install"
        installer.write_text(
            '#!/usr/bin/env python3\nimport os, pathlib, subprocess, sys\n'
            'paths = [pathlib.Path(arg) for arg in sys.argv[1:]]\n'
            'before = {p: p.stat().st_mode for p in paths if p.is_dir()}\n'
            f'result = subprocess.run([{shutil.which("install")!r}, *sys.argv[1:]])\n'
            'with open(pathlib.Path(os.environ["ENTRY"]) / "mode-changes", "a") as log:\n'
            '    for p, mode in before.items():\n'
            '        if p.is_dir() and p.stat().st_mode != mode: print(p, file=log)\n'
            'sys.exit(result.returncode)\n')
        installer.chmod(0o755)
        mcp = root / "mcp"
        mcp.write_text(MCP_STUB.replace("ENTRY", repr(str(root))).replace("PROBE", repr(failure))
                       .replace("DESKTOP", repr(PROOF_DESKTOP_ID)))
        mcp.chmod(0o755)
        real_timeout = shlex.quote(shutil.which("timeout"))
        scripts = {
            "timeout": '#!/bin/bash\n'
                       'if [[ "$FAIL_PROBE" == codex-*timeout && " $* " == *" codex exec "* ]]; then\n'
                       '  [[ "$1 $2 $3" == "--verbose --kill-after=5s 300" ]] || exit 68\n'
                       '  shift 3\n'
                       '  if [[ "$FAIL_PROBE" == codex-path-timeout ]]; then\n'
                       f'    {{ {real_timeout} --verbose --kill-after=0.1s 0.5s "$@"; status=$?; }} 2>"$ENTRY/timeout-diagnostic"\n'
                       '    while IFS= read -r line; do\n'
                       '      if [[ "$line" == timeout:* ]]; then line="/usr/bin/$line"; fi\n'
                       '      printf "%s\\n" "$line" >&2\n'
                       '    done < "$ENTRY/timeout-diagnostic"\n'
                       '    exit "$status"\n'
                       '  fi\n'
                       f'  exec {real_timeout} --verbose --kill-after=0.1s 0.5s "$@"\n'
                       'fi\n'
                       f'exec {real_timeout} "$@"\n',
            "systemctl": '#!/bin/bash\n'
                         '[[ "$1" == --user ]] || exit 64\n'
                         'shift\n'
                         'case "$1" in\n'
                         '  enable) [[ "$2" == /* && -f "$2" ]] || exit 65; printf "%s" "$2" > "$ENTRY/unit";;\n'
                         '  show) if [[ "$2" == --property=ExecStart ]]; then\n'
                         '    if [[ -f "$ENTRY/unit" ]]; then while IFS= read -r line; do\n'
                         '      if [[ "$line" == ExecStart=* ]]; then line="${line#ExecStart=\\"}"; echo "{ path=${line%\\"} ; argv[]=${line%\\"} ; }"; fi\n'
                         '    done < "$(<"$ENTRY/unit")"; fi; exit; fi\n'
                         '    if [[ -f "$ENTRY/unit" ]]; then read -r -d "" unit < "$ENTRY/unit"; printf "%s" "$unit"; fi;;\n'
                         '  restart) [[ "$2" == waldod.service && -f "$ENTRY/unit" ]] || exit 66; printf "%s" "$2" > "$ENTRY/restarted";;\n'
                         '  disable) [[ "$FAIL_PROBE" != service-stop ]] || exit 1\n'
                         '    [[ "$2 $3" == "--now waldod.service" ]] || exit 67; rm "$ENTRY/unit"; echo "service stopped" >> "$ENTRY/calls";;\n'
                         '  import-environment|daemon-reload) ;;\n'
                         '  *) exit 64;;\n'
                         'esac\n',
            "cargo": '#!/bin/bash\nroot=""\ncommand="$1 $2"\narguments=("$@")\n'
                     'while (($#)); do if [[ "$1" == --root ]]; then root="$2"; fi; if [[ "$1" == --path ]]; then package="${2##*/}"; fi; shift; done\n'
                     'declare -A program=([waldo-service]=waldod [waldo-cli]=waldo [waldo-mcp]=waldo-mcp)\n'
                     'case "$command" in\n'
                     '  "install --list") for package in "${!program[@]}"; do\n'
                     '    if [[ -f "$root/listed-$package" ]]; then printf "%s v0.1.0 (/checkout):\\n    %s\\n" "$package" "${program[$package]}"; fi; done; exit;;\n'
                     '  uninstall*) if [[ "$FAIL_PROBE" == removal-waits ]]; then echo "$$" > "$ENTRY/turn"; exec sleep 50; fi\n'
                     '    [[ "$FAIL_PROBE" != cargo-uninstall ]] || exit 1; for package in "${arguments[@]}"; do\n'
                     '    if [[ -v program[$package] ]]; then rm "$root/listed-$package" "$root/bin/${program[$package]}" || exit 1; fi; done; exit;;\n'
                     'esac\n'
                     'if [[ "$FAIL_PROBE" == build-waits ]]; then echo "$$" > "$ENTRY/turn"; exec sleep 50; fi\n'
                     'printf "cargo\\n" >> "$ENTRY/builds"\nprintf "%s" "$WALDO_SOURCE_REVISION" > "$ENTRY/revision-$package"\n'
                     'install -d "$root/bin"\ninstall -m 0755 "$ENTRY/daemon" "$root/bin/waldod"\n'
                     'install -m 0755 "$ENTRY/query" "$root/bin/waldo"\n'
                     'install -m 0755 "$ENTRY/mcp" "$root/bin/waldo-mcp"\n: > "$root/listed-$package"\n',
            "claude": '#!/bin/bash\necho "claude $1" >> "$ENTRY/calls"\n'
                      'if [[ "$1" == --version ]]; then [[ "$FAIL_PROBE" != claude && "$FAIL_PROBE" != claude-fails-* ]] || exit 41; echo fixture-version; exit; fi\n'
                      'if [[ "$1" == plugin ]]; then exec python3 "$ENTRY/claude_plugin.py" "$@"; fi\n'
                      '[[ "$FAIL_PROBE" != claude-turn ]] || exit 1\n'
                      'if [[ "$FAIL_PROBE" == claude-waits ]]; then echo "$$" > "$ENTRY/turn"; exec sleep 50; fi\n'
                      'if [[ "$FAIL_PROBE" == signed-out ]]; then\n'
                      '  echo \'{"type":"result","subtype":"success","is_error":true,"result":"Not logged in · Please run /login"}\'; exit 1; fi\n'
                      'prompt="$2"\n'
                      'while (($#)); do if [[ "$1" == --plugin-dir ]]; then plugin="$2"; fi; shift; done\n'
                      'python3 "$ENTRY/emit.py" "$plugin" "$prompt"\n',
            "agy": '#!/bin/bash\nexec python3 "$ENTRY/agy.py" "$@"\n',
            "codex": '#!/bin/bash\nexec python3 "$ENTRY/codex.py" "$@"\n',
            "git": f'#!/bin/bash\nif [[ "$FAIL_PROBE" == git-status && "$*" == *status* ]] || [[ "$FAIL_PROBE" == git-head && "$*" == *rev-parse* ]]; then exit 42; fi\nexec {shlex.quote(real_git)} "$@"\n',
            "sha256sum": f'#!/bin/bash\nif [[ "$FAIL_PROBE" == checksum && "$*" == *waldo-mcp* ]]; then rm -f -- "$1"; fi\nexec {shlex.quote(real_sha)} "$@"\n',
        }
        for name, content in scripts.items():
            if name in ("claude", "codex", "agy") and name not in agents:
                continue
            command = commands / name
            command.write_text(content)
            command.chmod(0o755)
        (root / "emit.py").write_text(
            'import json, os, pathlib, sys\nfrom prompt_reader import prompted_desktop\n'
            'state = pathlib.Path(os.environ.get("CLAUDE_CONFIG_DIR") or os.environ["HOME"]) / ".claude-fixture.json"\n'
            'source, p = "waldo@inline", pathlib.Path(sys.argv[1])\n'
            'if not sys.argv[1]:\n'
            '    held = json.loads(state.read_text())\n'
            '    source = [plugin for plugin in held["plugins"] if plugin.startswith("waldo@")][-1]\n'
            '    root = pathlib.Path(held["marketplaces"][source.split("@")[1]])\n'
            '    listed = json.loads((root / ".claude-plugin/marketplace.json").read_text())["plugins"]\n'
            '    p = root / next(plugin["source"] for plugin in listed if plugin["name"] == "waldo")\n'
            'v = json.loads((p / ".claude-plugin/plugin.json").read_text())["version"]\n'
            'events = ' + repr([
                init_event("waldo@inline", "PLACEHOLDER"), tool_use("o1", OBSERVE_TOOL),
                tool_result("o1", [image_block()], observation(True)), result_event("MCP_IMAGE_PROOF_OK")]) + '\n'
            'events[0]["plugins"][0].update(path=str(p), version=v, source=source)\n'
            'observed = next(e["tool_use_result"]["structuredContent"] for e in events if "tool_use_result" in e)\n'
            'observed["observation"]["desktop_id"] = prompted_desktop(sys.argv[2])\n'
            'for event in events: print(json.dumps(event))\n')
        (root / "prompt_reader.py").write_text(PROMPT_READER)
        (root / "claude_plugin.py").write_text(CLAUDE_PLUGIN_STUB)
        (root / "agy.py").write_text(AGY_STUB)
        (root / "codex.py").write_text(CODEX_STUB)
        (root / "agy-login").write_text("fixture login")
        (root / "codex-login.json").write_text('{"login":"fixture"}')
        install_root = root / "installation"
        runtime = runtime or root / "runtime"
        socket_parent = socket_parent or Path(runtime) / "waldo"
        profile_file = profile_file or install_root / "state/waldo/environment.json"
        invocation = self.env | {
                                    "PATH": str(commands), "ENTRY": str(root), "FAIL_PROBE": failure,
                                    "WAYLAND_DISPLAY": str(root / "stand-in-wayland"),
                                    "NIRI_SOCKET": str(root / "stand-in-niri.sock"),
                                    "WALDO_INSTALL_ROOT": str(install_root),
                                    "WALDO_ANTIGRAVITY_AUTH_SOURCE": str(root / "agy-login"),
                                    "WALDO_CODEX_AUTH_SOURCE": str(root / "codex-login.json"),
                                    "LIVE_DESKTOP_ID": LIVE_DESKTOP_ID,
                                    "WALDO_PROFILE_FILE": str(profile_file),
                                    "WALDO_RUNTIME_DIR": str(runtime),
                                    "WALDO_SERVICE_FILE": str(service_file or install_root / "home/.config/systemd/user/waldod.service"),
                                    "WALDO_SOCKET_PATH": str(socket_parent / "controller.sock")}
        if canonical:
            del invocation["WALDO_INSTALL_ROOT"]
            if service_file is None:
                del invocation["WALDO_SERVICE_FILE"]
            invocation["CODEX_HOME"] = str(root / "operator-codex")
            Path(invocation["CODEX_HOME"]).mkdir()
        invocation |= settings or {}
        self.invocation = {name: value for name, value in invocation.items() if value is not None}
        command = [BASH, str(REPO / "install-local"), *arguments]
        if interrupt:
            result = self.interrupted(command, root / "turn")
        else:
            result = subprocess.run(command, text=True, capture_output=True, timeout=60, env=self.invocation)
        if not profile_file.is_file():
            return result, None, install_root
        profile = json.loads(profile_file.read_text())
        return result, profile, install_root

    def interrupted(self, command, begun, env=None):
        """Run a command and press Ctrl+C once a file is there: the terminal
        signals every process of the foreground group."""
        running = subprocess.Popen(
            command, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env or self.invocation, start_new_session=True,
            # Bash cannot trap a signal that was ignored where it started.
            preexec_fn=lambda: signal.signal(signal.SIGINT, signal.SIG_DFL))
        try:
            deadline = time.monotonic() + 40
            while not (begun.exists() and begun.read_text()) and running.poll() is None and time.monotonic() < deadline:
                time.sleep(0.02)
            os.killpg(running.pid, signal.SIGINT)
            stdout, stderr = running.communicate(timeout=30)
        finally:
            if running.poll() is None:
                os.killpg(running.pid, signal.SIGKILL)
        return subprocess.CompletedProcess(command, running.returncode, stdout, stderr)

    def test_rehearsal_refuses_unsuitable_directories_without_installing_service(self):
        for target in ("runtime", "socket", "profile"):
            with self.subTest(target=target):
                directory = self.root / ("existing-" + target)
                directory.mkdir(mode=0o755)
                (directory / "keep").write_text("operator-owned")
                result, profile, install_root = self.rehearsal_entry(
                    runtime=directory if target == "runtime" else None,
                    socket_parent=directory if target in ("socket", "profile") else None,
                    profile_file=directory / "environment.json" if target == "profile" else None)
                self.assertEqual(directory.stat().st_mode & 0o777, 0o755)
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertIn(str(directory), result.stderr)
                self.assertFalse((install_root / "home/.config/systemd/user/waldod.service").exists())
                self.assertFalse(profile["installation"]["available"])
                self.assertIn("controller service installation", profile["installation"]["diagnostic"])
                shutil.rmtree(self.root / "entry")

    def test_rehearsal_adopts_private_directories_and_removes_only_created_ones(self):
        for target in ("runtime", "socket", "service", "service-spelling"):
            with self.subTest(target=target):
                directory = self.root / ("existing-" + target)
                directory.mkdir(mode=0o700)
                (directory / "keep").write_text("operator-owned")
                result, profile, _ = self.rehearsal_entry(
                    runtime=(str(directory) + "/." if target == "service-spelling" else
                             directory if target == "runtime" else None),
                    socket_parent=(self.root / "entry/other-socket" if target == "service-spelling" else
                                   directory if target in ("socket", "service") else None),
                    service_file=directory / "waldod.service" if target.startswith("service") else None)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertTrue(profile["installation"]["available"])
                self.assertEqual(directory.stat().st_mode & 0o777, 0o700)
                changed = (self.root / "entry/mode-changes").read_text().splitlines()
                self.assertNotIn(str(directory), changed)
                self.assertEqual((directory / "keep").read_text(), "operator-owned")
                if target == "runtime":
                    self.assertFalse((directory / "waldo").exists())
                else:
                    self.assertFalse((self.root / "entry/runtime").exists())
                shutil.rmtree(self.root / "entry")

    def test_canonical_install_carries_overrides_to_the_service_and_installed_agent(self):
        config = self.root / "custom config"
        marketplace_root = self.root / "custom marketplace"
        marketplace = marketplace_root / ".agents/plugins/marketplace.json"
        plugin = self.root / "external plugin"
        cargo = self.root / "custom binaries"
        service = self.root / "custom unit/waldod.service"
        socket = self.root / "custom socket/controller.sock"
        result, profile, _ = self.rehearsal_entry(
            agents=("codex",), canonical=True, settings={
                "XDG_CONFIG_HOME": str(config), "WALDO_MARKETPLACE": str(marketplace),
                "WALDO_MARKETPLACE_NAME": "workshop", "WALDO_PLUGIN_HOME": str(plugin),
                "WALDO_CARGO_INSTALL_ROOT": str(cargo), "WALDO_SERVICE_FILE": str(service),
                "WALDO_SOCKET_PATH": str(socket), "WALDO_MODEL_IMAGE_MAX_EDGE": "800",
            })
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(profile["installation"]["available"])
        self.assertEqual((self.root / "entry/unit").read_text(), str(service))
        self.assertEqual((self.root / "entry/restarted").read_text(), "waldod.service")
        cli = next(line for line in result.stdout.splitlines() if line.endswith(" --desktop live query"))
        self.assertEqual(shlex.split(cli), [
            str(cargo / "bin/waldo"), "--desktop", "live", "query"])
        # The command finds the rest beside itself, whatever shell runs it.
        recorded = json.loads((cargo / "share/waldo/installation.json").read_text())
        self.assertEqual(recorded["environment"], {
            "WALDO_SOCKET_PATH": str(socket), "WALDO_MODEL_IMAGE_MAX_EDGE": "800", "XDG_CONFIG_HOME": str(config)})
        record = profile["installation"]["agents"]["codex"]
        installed = Path(record["plugin_manifest"]["path"]).parent.parent
        server = json.loads((installed / ".mcp.json").read_text())["mcpServers"]["waldo"]
        self.assertEqual(server["command"], str(cargo / "bin/waldo-mcp"))
        self.assertEqual(server["env"], {
            "WALDO_SOCKET_PATH": str(socket), "WALDO_MODEL_IMAGE_MAX_EDGE": "800", "XDG_CONFIG_HOME": str(config),
        })
        unit = service.read_text()
        environment = json.loads((self.root / "entry/mcp-environment").read_text())
        for name, value in server["env"].items():
            self.assertEqual(environment.get(name), value, name)
            self.assertIn(f'Environment="{name}={value}"', unit)
        self.assertEqual((marketplace.parent / "waldo-local").resolve(), plugin)

    def test_canonical_install_refuses_a_mask_at_the_default_unit_path(self):
        unit = Path(self.env["HOME"]) / ".config/systemd/user/waldod.service"
        unit.parent.mkdir(parents=True)
        unit.symlink_to("/dev/null")
        result, profile, _ = self.rehearsal_entry(canonical=True, managed_unit=unit)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("systemctl --user unmask waldod.service", result.stderr)
        self.assertIsNone(profile)
        self.assertEqual(unit.readlink(), Path("/dev/null"))
        self.assertFalse((self.root / "entry/builds").exists())

    def test_configured_mask_outside_the_manager_names_the_file(self):
        requested = self.root / "requested/waldod.service"
        requested.parent.mkdir()
        requested.symlink_to("/dev/null")
        for canonical in (False, True):
            with self.subTest(canonical=canonical):
                result, profile, _ = self.rehearsal_entry(canonical=canonical, service_file=requested)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(str(requested), result.stderr)
                self.assertIn("Set WALDO_SERVICE_FILE", result.stderr)
                self.assertNotIn("systemctl --user unmask", result.stderr)
                self.assertEqual(requested.readlink(), Path("/dev/null"))
                self.assertFalse((self.root / "entry/builds").exists())
                self.assertIsNone(profile)

    def test_canonical_install_refuses_a_competing_managed_unit_before_building(self):
        managed = self.root / "managed/waldod.service"
        managed.parent.mkdir()
        for masked in (False, True):
            with self.subTest(masked=masked):
                if masked:
                    managed.unlink()
                    managed.symlink_to("/dev/null")
                else:
                    managed.write_text("existing unit")
                requested = self.root / "requested/waldod.service"
                result, profile, _ = self.rehearsal_entry(
                    canonical=True, service_file=requested, managed_unit=managed)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("systemctl --user unmask waldod.service" if masked else str(managed), result.stderr)
                self.assertIsNone(profile)
                self.assertFalse(requested.exists())
                self.assertFalse((self.root / "entry/builds").exists())

    def test_timed_out_proof_names_the_agent_and_continues(self):
        result, profile, install_root = self.rehearsal_entry(
            failure="codex-timeout", agents=("codex", "agy"))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Codex CLI: proof timed out after 300s (codex exec)", result.stderr)
        self.assertNotIn("Killed", result.stderr)
        self.assertLess(self.calls().index("codex exec"), self.calls().index("agy -p"))
        self.assertFalse(profile["installation"]["available"])
        self.assertIn("plugin installation and proof in Codex CLI", profile["installation"]["diagnostic"])
        self.assertFalse((install_root / "codex/auth.json").exists())
        self.assertFalse((install_root / "home/.gemini/antigravity-cli/antigravity-oauth-token").exists())
        self.assertFalse((self.root / "entry/runtime").exists())

    def test_timed_out_proof_accepts_a_path_qualified_monitor_diagnostic(self):
        result, _, _ = self.rehearsal_entry(failure="codex-path-timeout", agents=("codex",))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Codex CLI: proof timed out after 300s (codex exec)", result.stderr)

    def test_agent_failure_before_the_deadline_is_reported_by_status(self):
        for failure, status in (("codex-exit-124", 124), ("codex-killed", 137)):
            with self.subTest(failure=failure):
                result, _, _ = self.rehearsal_entry(failure=failure, agents=("codex",))
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(f"Codex CLI: codex exec failed (exit {status})", result.stderr)
                self.assertNotIn("proof timed out", result.stderr)
                if status == 124:
                    self.assertIn("timeout: sending signal TERM to command fixture", result.stderr)

    def test_profile_reports_availability_only_for_exercised_capabilities(self):
        result, profile, _ = self.rehearsal_entry()
        self.assertEqual(result.returncode, 0, result.stderr)
        capabilities = profile["capabilities"]
        self.assertEqual({name for name, entry in capabilities.items() if entry["available"]},
                         {"niri_ipc", "private_desktop"})
        for name in ("screencopy", "virtual_pointer", "virtual_keyboard", "clipboard", "accessibility", "x11"):
            self.assertEqual(capabilities[name], {
                "available": False, "version": None, "limitation": "not exercised by the installer"})
        self.assertEqual(capabilities["driving_indicator"]["limitation"], "not implemented")

    def test_the_proofs_look_at_a_private_desktop_that_ends_with_them(self):
        agents = ("claude", "codex", "agy")
        turns = {"claude -p", "codex exec", "agy -p"}
        for probe, status in (("", 0), ("codex-turn", 1), ("private-end", 1), ("private-gone", 1)):
            with self.subTest(probe=probe):
                result, profile, _ = self.rehearsal_entry(failure=probe, agents=agents)
                self.assertEqual(result.returncode, status, result.stderr)
                calls = self.calls()
                self.assertEqual(calls.count("waldo start"), 1)
                self.assertEqual(calls.count("waldo end"), 1)
                proofs = calls[calls.index("waldo start"):calls.index("waldo end")]
                self.assertLessEqual(turns, set(proofs))
                self.assertEqual(profile["installation"]["available"], status == 0)
                if probe == "private-end":
                    self.assertIn("a process is left", result.stderr)
                if probe == "private-gone":
                    self.assertIn("not ended cleanly: controller socket I/O failed", result.stderr)
                shutil.rmtree(self.root / "entry")

    def test_without_a_private_desktop_no_agent_looks_at_anything(self):
        agents = ("claude", "codex", "agy")
        # A machine that cannot run one still gets Waldo, unproved.
        result, profile, _ = self.rehearsal_entry(failure="private-missing", agents=agents)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("No agent has tried it yet", result.stdout)
        self.assertIn("Xvfb is not on PATH", result.stdout)
        self.assertIn("\nAdding Waldo to Codex CLI.\n", result.stdout)
        self.assertNotIn("proved", result.stdout)
        self.assertNotIn("having it take", result.stdout)
        installation = profile["installation"]
        self.assertTrue(installation["available"])
        self.assertFalse(installation["plugin_loaded"] or installation["mcp_image_delivery"])
        self.assertEqual(installation["proof_limitation"], "Xvfb is not on PATH")
        for agent in agents:
            self.assertIsNone(installation["agents"][agent]["proof"])
        for call in ("claude -p", "codex exec", "agy -p", "waldo start", "waldo end"):
            self.assertNotIn(call, self.calls())
        self.assertIn("agy plugin install", self.calls())
        shutil.rmtree(self.root / "entry")

        # One that should start and does not is a fault to be told of.
        result, profile, _ = self.rehearsal_entry(failure="private-start", agents=agents)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("the compositor exited", result.stderr)
        self.assertIn("private desktop for the proofs", profile["installation"]["diagnostic"])
        self.assertNotIn("claude -p", self.calls())
        self.assertNotIn("waldo end", self.calls())
        shutil.rmtree(self.root / "entry")

        # Nor is one left running that starts and then does not answer.
        result, profile, _ = self.rehearsal_entry(failure="private-query", agents=agents)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("did not answer a query: the compositor exited", result.stderr)
        self.assertNotIn("claude -p", self.calls())
        self.assertEqual(self.calls().count("waldo end"), 1)

    def test_required_metadata_failure_records_unavailable_at_recording_stage(self):
        for probe in ("checksum", "git-status", "git-head"):
            with self.subTest(probe=probe):
                result, profile, _ = self.rehearsal_entry(failure=probe)
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertFalse(profile["installation"]["available"])
                self.assertIn("verified environment recording", profile["installation"]["diagnostic"])
                self.assertNotIn("source_tree_clean", profile["installation"])
                shutil.rmtree(self.root / "entry")

    def calls(self):
        """The agent invocations the last entry-point run made, in order."""
        log = self.root / "entry/calls"
        return log.read_text().splitlines() if log.exists() else []

    def test_any_one_supported_agent_alone_is_installed_and_proved(self):
        # The count of images each judge records, by what its transcript shows.
        images = {"claude": "image_results", "codex": "image_results", "agy": "saved_images"}
        for agent in ("claude", "codex", "agy"):
            with self.subTest(agent=agent):
                result, profile, install_root = self.rehearsal_entry(agents=(agent,))
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertTrue(profile["installation"]["available"])
                agents = profile["installation"]["agents"]
                self.assertEqual(sorted(agents), ["agy", "claude", "codex"])
                for name, record in agents.items():
                    self.assertEqual(record["present"], name == agent, record)
                self.assertEqual(agents[agent]["proof"][images[agent]], 1)
                self.assertIn({"claude": "Claude Code", "codex": "Codex CLI", "agy": "Antigravity CLI"}[agent], result.stdout)
                shutil.rmtree(self.root / "entry")

    def test_every_present_agent_is_proved_and_a_failed_proof_fails_the_installation(self):
        result, profile, install_root = self.rehearsal_entry(agents=("claude", "agy"))
        self.assertEqual(result.returncode, 0, result.stderr)
        agents = profile["installation"]["agents"]
        self.assertTrue(agents["claude"]["present"] and agents["agy"]["present"])
        self.assertEqual(agents["agy"]["version"], "fixture-agy")
        manifest = Path(agents["agy"]["plugin_manifest"]["path"])
        self.assertEqual(manifest, install_root / "home/.gemini/config/plugins/waldo/.antigravity-plugin/plugin.json")
        self.assertIn("Waldo is installed and works in Claude Code and Antigravity CLI.\n", result.stdout)
        # Its service has gone, so it sends nobody off to use it.
        self.assertIn(f"This was a rehearsal in {install_root}, ", result.stdout)
        self.assertNotIn("Ask for something", result.stdout)
        self.assertNotIn("To query this installation from a shell", result.stdout)
        # The rehearsal's linked login does not outlive it.
        self.assertFalse((install_root / "home/.gemini/antigravity-cli/antigravity-oauth-token").is_symlink())
        shutil.rmtree(self.root / "entry")

        # Each failure, whichever agent's and at whichever step, fails the
        # installation naming that agent, and every other agent's proof turn
        # still runs. The agents run in the order claude, codex, agy.
        turns = {"claude": "claude -p", "codex": "codex exec", "agy": "agy -p"}
        for probe, failed, diagnostic in (
                ("claude", "claude", "could not obtain the Claude Code version"),
                ("claude-turn", "claude", "claude -p failed"),
                ("codex", "codex", "could not obtain the Codex CLI version"),
                ("codex-turn", "codex", "codex exec failed"),
                ("agy-proof", "agy", "did not prove plugin loading")):
            with self.subTest(probe=probe):
                result, profile, install_root = self.rehearsal_entry(
                    failure=probe, agents=("claude", "codex", "agy"))
                names = {"claude": "Claude Code", "codex": "Codex CLI", "agy": "Antigravity CLI"}
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertIn(f"{names[failed]}: ", result.stderr)
                self.assertIn(diagnostic, result.stderr)
                for other in set(names) - {failed}:
                    self.assertNotIn(f"{names[other]}: ", result.stderr)
                    self.assertIn(turns[other], self.calls())
                self.assertFalse(profile["installation"]["available"])
                self.assertIn(f"plugin installation and proof in {names[failed]}: {names[failed]}: ",
                              profile["installation"]["diagnostic"])
                shutil.rmtree(self.root / "entry")

    def test_an_interrupted_proof_is_no_fault_and_leaves_nothing_running(self):
        for canonical in (False, True):
            with self.subTest(canonical=canonical):
                result, profile, _ = self.rehearsal_entry(
                    failure="claude-waits", canonical=canonical, interrupt=True)
                self.assertEqual(result.returncode, 130, result.stderr)
                self.assertIn("interrupted during Claude Code plugin installation and proof. Nothing needs correcting",
                              result.stderr)
                self.assertIn("\nAdding Waldo to Claude Code and having it take one picture", result.stdout)
                for untrue in ("not ended cleanly", "failed", "Correct what"):
                    self.assertNotIn(untrue, result.stderr)
                diagnostic = profile["installation"]["diagnostic"]
                self.assertIn("was interrupted during Claude Code", diagnostic)
                self.assertIn("Nothing needs correcting", diagnostic)
                self.assertFalse(profile["installation"]["available"])
                self.assertEqual(self.calls().count("waldo end"), 1)
                turn = int((self.root / "entry/turn").read_text())
                self.assertFalse(Path(f"/proc/{turn}").exists(), "the agent's turn is still running")
                shutil.rmtree(self.root / "entry")

    def test_a_failed_proof_gives_the_agents_own_words(self):
        result, profile, _ = self.rehearsal_entry(failure="signed-out", agents=("claude", "codex", "agy"))
        self.assertNotEqual(result.returncode, 0)
        for said in ("Claude Code: claude -p failed (exit 1). It said: Not logged in · Please run /login",
                     "Codex CLI: codex exec failed (exit 1). It said: Error: Not logged in. Run `codex login`.",
                     "Antigravity CLI: agy -p failed (exit 1). It said: authentication failed or timed out"):
            self.assertIn(said, result.stderr)
            self.assertIn(said.removesuffix("."), profile["installation"]["diagnostic"])

        # A turn that ran to its end and proved nothing says what it lacked,
        # with nothing in it that could drive the person's terminal.
        transcript = self.write_transcript("reply", [result_event("\x1b[31mThe Waldo tools\nare missing.")])
        self.assertEqual(self.successful_steps(f"agent_account claude {shlex.quote(str(transcript))}"),
                         ". It said: [31mThe Waldo tools are missing.")
        transcript = self.write_transcript("proved", [result_event("MCP_IMAGE_PROOF_OK")])
        self.assertEqual(self.successful_steps(f"agent_account claude {shlex.quote(str(transcript))}"), "")

    def test_an_argument_prints_usage_and_stops_before_anything_is_built(self):
        for arguments, status, stream in ((("--help",), 0, "stdout"), (("-h",), 0, "stdout"),
                                          (("--frob",), 2, "stderr"), (("--help", "x"), 2, "stderr")):
            with self.subTest(arguments=arguments):
                result, profile, install_root = self.rehearsal_entry(arguments=arguments)
                self.assertEqual(result.returncode, status, result.stderr)
                self.assertIn("Usage: ./install-local", getattr(result, stream))
                self.assertIsNone(profile)
                self.assertFalse(install_root.exists())
                shutil.rmtree(self.root / "entry")

    def test_with_no_supported_agent_the_mcp_server_itself_is_proved(self):
        result, profile, install_root = self.rehearsal_entry(agents=())
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.calls(), ["waldo start", "mcp query", "mcp observe", "waldo end"])
        self.assertIn("\nChecking that Waldo's MCP server works.", result.stdout)
        self.assertIn("returned a picture of a private desktop", result.stdout)
        self.assertIn("No agent has tried it yet", result.stdout)
        # The rehearsal's controller has gone, so there is nothing to connect to.
        self.assertNotIn("mcpServers", result.stdout)
        installation = profile["installation"]
        self.assertTrue(installation["available"])
        self.assertFalse(installation["plugin_loaded"] or installation["mcp_image_delivery"])
        self.assertEqual(installation["server_proof"], {
            "initialized": True, "controller_answered": True, "image_results": 1})
        self.assertIsNone(installation["proof_limitation"])
        self.assertEqual(installation["agents"], {name: {"present": False} for name in ("claude", "codex", "agy")})
        self.assertEqual({name for name, entry in profile["capabilities"].items() if entry["available"]},
                         {"niri_ipc", "private_desktop"})
        self.assertFalse((self.root / "entry/runtime").exists())

    def test_the_connection_it_prints_is_the_one_it_proved(self):
        config = self.root / "custom config"
        cargo = self.root / "custom binaries"
        plugin = self.root / "custom plugin"
        result, _, _ = self.rehearsal_entry(agents=(), canonical=True, settings={
            "XDG_CONFIG_HOME": str(config), "WALDO_CARGO_INSTALL_ROOT": str(cargo),
            "WALDO_PLUGIN_HOME": str(plugin), "WALDO_MODEL_IMAGE_MAX_EDGE": "800"})
        self.assertEqual(result.returncode, 0, result.stderr)
        printed = result.stdout
        server = json.loads(printed[printed.index("\n{\n"):printed.index("\n}\n") + 3])["mcpServers"]["waldo"]
        self.assertEqual(server, {"command": str(cargo / "bin/waldo-mcp"), "env": {
            "XDG_RUNTIME_DIR": self.env["XDG_RUNTIME_DIR"], "XDG_CONFIG_HOME": str(config),
            "WALDO_SOCKET_PATH": str(self.root / "entry/runtime/waldo/controller.sock"),
            "WALDO_MODEL_IMAGE_MAX_EDGE": "800"}})
        # An agent may pass on nothing of its own environment but these two.
        given = json.loads((self.root / "entry/mcp-environment").read_text())
        given.pop("LC_CTYPE", None)  # Python's own, where no locale is set.
        self.assertEqual(given, server["env"] | {
            "HOME": self.env["HOME"], "PATH": str(self.root / "entry/commands")})
        skill = plugin / "skills/desktop-control"
        self.assertTrue((skill / "SKILL.md").is_file())
        self.assertIn(str(skill), printed)
        self.assertIn(f"3. Put {cargo / 'bin'} on the PATH", printed)
        # The agent's own shell runs the waldo command, which has a record of
        # what only the server was given.
        self.assertNotIn("in its environment too", printed)
        self.assertIn("\n4. Quit it if it is running, open it again", printed)

    def test_the_connection_steps_leave_out_what_the_agent_already_has(self):
        printed = self.successful_steps(
            'resolve_installation\nproof_desktop_missing=""\ninstall -D /dev/null "$waldo_bin"\n'
            'chmod +x "$waldo_bin"\nPATH="$bin_dir:$PATH"\nprint_connection')
        self.assertNotIn("on the PATH", printed)
        self.assertNotIn("WALDO_SOCKET_PATH", printed)
        self.assertIn("3. Quit it if it is running", printed)

    def test_the_trial_on_the_persons_desktop_says_they_are_asked(self):
        printed = self.successful_steps(
            'resolve_installation\nproof_desktop_missing="no Xvfb"\nprint_connection')
        self.assertIn("look at my own desktop", printed)
        self.assertIn("You are asked before the agent looks.", printed)

    def test_the_connection_is_printed_beside_a_proved_agent(self):
        result, profile, _ = self.rehearsal_entry(agents=("codex",), canonical=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('"mcpServers"', result.stdout)
        self.assertIn("Waldo is installed and works in Codex CLI.\nAsk for something to be done in an application",
                      result.stdout)
        self.assertIn("It asks you before it uses your own desktop.\n", result.stdout)
        self.assertNotIn("rehearsal", result.stdout)
        self.assertIsNone(profile["installation"]["server_proof"])
        self.assertNotIn("mcp query", self.calls())

    def test_a_server_proof_without_a_private_desktop_looks_at_nothing(self):
        result, profile, _ = self.rehearsal_entry(failure="private-missing", agents=())
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.calls(), ["mcp stop"])
        self.assertIn("Xvfb is not on PATH", result.stdout)
        self.assertNotIn("returned a picture", result.stdout)
        self.assertEqual(profile["installation"]["server_proof"], {
            "initialized": True, "controller_answered": True, "image_results": 0})
        self.assertEqual(profile["installation"]["proof_limitation"], "Xvfb is not on PATH")

    def test_a_server_that_fails_its_proof_fails_the_installation(self):
        for probe, stage, diagnostic, ended in (
                ("mcp-dies", "proof of the MCP server", "stopped or did not answer", True),
                ("mcp-refuses", "proof of the MCP server", "the desktop backend failed", True),
                ("mcp-elsewhere", "proof of the MCP server", '"image_results":0', True),
                ("private-start", "private desktop for the proofs", "the compositor exited", False),
                ("private-query", "private desktop for the proofs", "the compositor exited", True),
                ("private-end", "end of the private desktop for the proofs", "a process is left", True)):
            with self.subTest(probe=probe):
                result, profile, _ = self.rehearsal_entry(failure=probe, agents=())
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertIn(diagnostic, result.stderr)
                self.assertFalse(profile["installation"]["available"])
                self.assertIn(stage, profile["installation"]["diagnostic"])
                self.assertEqual(self.calls().count("waldo end"), int(ended))
                shutil.rmtree(self.root / "entry")

    def test_paths_every_binding_must_agree_on_are_made_absolute_or_refused(self):
        relative_socket = self.steps("resolve_installation", WALDO_SOCKET_PATH="relative/controller.sock")
        self.assertNotEqual(relative_socket.returncode, 0)
        self.assertIn("WALDO_SOCKET_PATH must be an absolute path", relative_socket.stderr)

        other_unit = self.steps("resolve_installation",
                                WALDO_SERVICE_FILE=str(self.root / "units/other.service"))
        self.assertNotEqual(other_unit.returncode, 0)
        self.assertIn("waldod.service", other_unit.stderr)

        plugin_home = self.successful_steps('resolve_installation\nprintf %s "$plugin_home"',
                                            WALDO_PLUGIN_HOME="relative/plugin")
        self.assertTrue(Path(plugin_home).is_absolute(), plugin_home)

    def test_the_canonical_unit_follows_an_absolute_config_home(self):
        config_home = self.root / "config"
        service = self.successful_steps('resolve_installation\nprintf %s "$service_file"',
                                        XDG_CONFIG_HOME=str(config_home))
        self.assertEqual(Path(service), config_home / "systemd/user/waldod.service")

    def uninstall(self, *arguments, commands=(), interrupt=False, **environment):
        """Remove what rehearsal_entry installed, from a shell with none of
        the settings it was installed with but the rehearsal's own. With
        interrupt, Ctrl+C is pressed where the probe removal-waits stays."""
        given = {name: value for name, value in self.invocation.items()
                 if not name.startswith("WALDO_") or name == "WALDO_INSTALL_ROOT"}
        given.pop("XDG_CONFIG_HOME", None)
        for name in commands:
            (self.root / "entry/commands" / name).unlink()
        if interrupt:
            return self.interrupted([BASH, str(REPO / "uninstall-local"), *arguments],
                                    self.root / "entry/turn", given | environment)
        return subprocess.run([BASH, str(REPO / "uninstall-local"), *arguments], text=True,
                              capture_output=True, timeout=60, env=given | environment)

    def files(self):
        """Everything outside the test's own machinery, with its contents."""
        found = {}
        for path in sorted(self.root.rglob("*")):
            name = path.relative_to(self.root)
            if name.parts[0] == "entry" and (len(name.parts) < 2 or name.parts[1] != "operator-codex"):
                continue
            found[str(name)] = path.read_bytes() if path.is_file() and not path.is_symlink() else None
        return found

    def test_uninstalling_leaves_a_home_as_the_installer_found_it(self):
        before = self.files()
        result, _, _ = self.rehearsal_entry(agents=("claude", "codex", "agy"), canonical=True, settings={
            "WALDO_PROFILE_FILE": str(self.root / "home/.local/state/waldo/environment.json")})
        self.assertEqual(result.returncode, 0, result.stderr)

        removed = self.uninstall()

        self.assertEqual(removed.returncode, 0, removed.stderr)
        self.assertIn("service stopped", self.calls())
        self.assertFalse((self.root / "entry/unit").exists())
        for agent in ("Claude Code", "the Codex CLI", "the Antigravity CLI"):
            self.assertIn(f"the plugin from {agent}", removed.stdout)
        # What is left of the agents' own is their record of having no plugin.
        after = self.files()
        self.assertEqual(json.loads(after.pop("home/.claude-fixture.json")), {"marketplaces": {}, "plugins": []})
        kept = {name for name, content in after.items() if "waldo" in name.lower() or content and b"waldo" in content}
        self.assertEqual(kept, set())
        ours = {"home/.agents", "home/.config", "home/.local", "home/.cargo"}
        self.assertEqual({name for name in after if name in ours}, set())
        self.assertEqual({name: after[name] for name in before if name in after}, before)

        again = self.uninstall()
        self.assertEqual(again.returncode, 0, again.stderr)
        self.assertIn("No installation of Waldo was found", again.stdout)

    def test_uninstalling_keeps_everything_waldo_did_not_put_there(self):
        home = Path(self.env["HOME"])
        marketplace = home / ".agents/plugins/marketplace.json"
        beside = home / ".local/share/waldo/plugins/.claude-plugin/marketplace.json"
        notes = {"name": "notes", "source": "./notes"}
        for manifest in (marketplace, beside):
            manifest.parent.mkdir(parents=True)
            manifest.write_text(json.dumps({"name": "mine", "note": "kept", "plugins": [notes]}, indent=2) + "\n")
            manifest.chmod(0o640)
        config = home / ".config"
        kept = {config / "waldo/settings": "WALDO_LEASE_IDLE_TIMEOUT_SECONDS=60\n",
                config / "waldo/permissions/live-desktop": "",
                config / "systemd/user/other.service": "[Unit]\n",
                home / ".cargo/bin/ripgrep": "theirs",
                marketplace: marketplace.read_text(), beside: beside.read_text()}
        for path, content in kept.items():
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(content)
        result, _, _ = self.rehearsal_entry(agents=("claude", "codex"), canonical=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        drop_in = config / "systemd/user/waldod.service.d/mine.conf"
        drop_in.parent.mkdir()
        drop_in.write_text("[Service]\n")

        removed = self.uninstall()

        self.assertEqual(removed.returncode, 0, removed.stderr)
        for path, content in kept.items():
            self.assertEqual(path.read_text(), content, path)
        self.assertTrue(drop_in.exists())
        for said in (config / "waldo/settings", drop_in.parent, marketplace, beside):
            self.assertIn(str(said), removed.stdout)
        self.assertIn("permission for agents to use your desktop, windows you are signed in to included, without asking", removed.stdout)
        self.assertFalse((home / ".cargo/bin/waldo").exists())
        # The marketplace still holds a plugin of theirs, so it stays registered.
        held = json.loads((home / ".claude-fixture.json").read_text())
        self.assertEqual(held, {"marketplaces": {"mine": str(beside.parents[1])}, "plugins": []})

    def test_an_installation_with_places_of_its_own_is_found_without_naming_them(self):
        config, cargo, plugin = (self.root / name for name in ("custom config", "custom binaries", "custom plugin"))
        service = self.root / "custom unit/waldod.service"
        marketplace = self.root / "custom marketplace/.agents/plugins/marketplace.json"
        result, _, _ = self.rehearsal_entry(agents=("claude", "codex"), canonical=True, settings={
            "XDG_CONFIG_HOME": str(config), "WALDO_CARGO_INSTALL_ROOT": str(cargo),
            "WALDO_PLUGIN_HOME": str(plugin), "WALDO_SERVICE_FILE": str(service),
            "WALDO_MARKETPLACE": str(marketplace), "WALDO_MARKETPLACE_NAME": "workshop"})
        self.assertEqual(result.returncode, 0, result.stderr)

        removed = self.uninstall()

        self.assertEqual(removed.returncode, 0, removed.stderr)
        for path in (cargo, plugin, service.parent, marketplace.parents[2]):
            self.assertFalse(path.exists(), path)
        self.assertFalse((self.root / "entry/operator-codex/marketplace-root").exists())

    def test_every_recorded_place_is_the_same_from_any_directory(self):
        work, elsewhere = self.root / "work", self.root / "elsewhere"
        for directory in (work, elsewhere):
            directory.mkdir()
        record = json.loads(self.successful_steps(
            'cd "$WORK"\nresolve_installation\npresent_agents=(claude codex)\n'
            'record_installation\ncat "$installation_record"',
            WORK=str(work), WALDO_PROFILE_FILE="state/environment.json", CODEX_HOME="codex",
            CLAUDE_CONFIG_DIR="claude", WALDO_PLUGIN_HOME="plugin", WALDO_CARGO_INSTALL_ROOT="cargo",
            WALDO_SERVICE_FILE="unit/waldod.service",
            WALDO_MARKETPLACE="market/.agents/plugins/marketplace.json"))
        for name, place in (("profile_file", "state/environment.json"), ("codex_home", "codex"),
                            ("claude_config_dir", "claude"), ("plugin_home", "plugin"),
                            ("service_file", "unit/waldod.service"),
                            ("marketplace", "market/.agents/plugins/marketplace.json")):
            self.assertEqual(record[name], str(work / place), name)
        self.assertEqual([path for path in record["created"] if not path.startswith("/")], [])

        # Removal from another directory takes the recorded file and leaves
        # the one that happens to have the same relative path there.
        for directory in (work, elsewhere):
            (directory / "state").mkdir()
            (directory / "state/environment.json").write_text('{"installation":{"mode":"canonical"}}')
        commands = self.root / "no-agents"
        commands.mkdir()
        for name in ("bash", "jq", "realpath", "dirname", "basename", "id", "grep", "sort", "rm", "rmdir", "ls", "find", "cat", "tail"):
            (commands / name).symlink_to(shutil.which(name))
        (commands / "systemctl").write_text(f"#!{BASH}\n")
        (commands / "systemctl").chmod(0o755)
        removed = subprocess.run([BASH, str(REPO / "uninstall-local")], cwd=elsewhere, text=True,
                                 capture_output=True, timeout=60, env=self.env | {
                                     "PATH": str(commands), "WALDO_CARGO_INSTALL_ROOT": str(work / "cargo")})
        self.assertFalse((work / "state").exists(), removed.stderr)
        self.assertTrue((elsewhere / "state/environment.json").exists())

    def test_an_upgrade_remembers_what_the_first_installation_made(self):
        manifest = Path(self.env["HOME"]) / ".local/share/waldo/plugins/.claude-plugin/marketplace.json"
        for _ in range(2):
            result, _, _ = self.rehearsal_entry(agents=("claude",), canonical=True)
            self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(manifest.exists())
        removed = self.uninstall()
        self.assertEqual(removed.returncode, 0, removed.stderr)
        self.assertFalse(manifest.exists())
        self.assertFalse((Path(self.env["HOME"]) / ".local").exists())

    def test_removal_leaves_nothing_of_a_waldo_older_than_the_record(self):
        home = Path(self.env["HOME"])
        market = self.root / "market/.agents/plugins/marketplace.json"
        profile = {"WALDO_PROFILE_FILE": str(home / ".local/state/waldo/environment.json")}
        # Codex reaches a plugin copy outside its marketplace by a link.
        linked = profile | {"WALDO_MARKETPLACE": str(market)}
        agents = ("claude", "codex", "agy")
        for settings in (profile, linked):
            for upgraded in (True, False):
                with self.subTest(linked=settings is linked, upgraded=upgraded):
                    result, _, _ = self.rehearsal_entry(agents=agents, canonical=True, settings=settings)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.forget_record(home / ".cargo")
                    if upgraded:
                        codex = shutil.copytree(self.root / "entry/operator-codex", self.root / "codex")
                        result, _, _ = self.rehearsal_entry(
                            agents=agents, canonical=True, managed_unit=home / ".config/systemd/user/waldod.service",
                            settings={name: None for name in settings} | {"CODEX_HOME": str(codex)})
                        self.assertEqual(result.returncode, 0, result.stderr)

                    removed = self.uninstall()

                    self.assertEqual(removed.returncode, 0, removed.stderr)
                    held = json.loads((home / ".claude-fixture.json").read_text())
                    self.assertEqual(held, {"marketplaces": {}, "plugins": []})
                    for gone in (".local/share/waldo", ".local/state/waldo", ".agents/plugins"):
                        self.assertFalse((home / gone).exists(), gone)
                    self.assertFalse(market.parent.exists())
                    self.assertNotIn("marketplace.json", removed.stdout)
                    self.assertNotIn("waldo-local", removed.stdout)
                    shutil.rmtree(self.root / "codex", ignore_errors=True)

    def test_a_marketplace_of_the_persons_own_outlasts_a_waldo_older_than_the_record(self):
        home = Path(self.env["HOME"])
        marketplace = home / ".agents/plugins/marketplace.json"
        beside = self.root / "mine/.claude-plugin/marketplace.json"
        for manifest in (marketplace, beside):
            manifest.parent.mkdir(parents=True)
            manifest.write_text(json.dumps({"name": "mine", "note": "kept", "plugins": []}, indent=2) + "\n")
        before = {manifest: manifest.read_text() for manifest in (marketplace, beside)}
        result, _, _ = self.rehearsal_entry(agents=("claude", "codex"), canonical=True, settings={
            "WALDO_PLUGIN_HOME": str(self.root / "mine/waldo")})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.forget_record(home / ".cargo")
        result, _, _ = self.rehearsal_entry(agents=("claude", "codex"), canonical=True,
                                            managed_unit=home / ".config/systemd/user/waldod.service")
        self.assertEqual(result.returncode, 0, result.stderr)

        removed = self.uninstall()

        self.assertEqual(removed.returncode, 0, removed.stderr)
        self.assertEqual({manifest: manifest.read_text() for manifest in before}, before)
        held = json.loads((home / ".claude-fixture.json").read_text())
        self.assertEqual(held, {"marketplaces": {"mine": str(self.root / "mine")}, "plugins": []})
        self.assertFalse((self.root / "mine/waldo").exists())

    # Another shell: nothing the installer was given, and other places for
    # everything a shell can set for programs in general.
    def another_shell(self):
        elsewhere = self.root / "elsewhere"
        return {name: None for name in self.invocation if name.startswith("WALDO_")} | {
            name: str(elsewhere / name) for name in (
                "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "CARGO_HOME", "CLAUDE_CONFIG_DIR")}

    def installed_files(self):
        """What is there but for Codex's cache, which has a copy for each run."""
        return {name for name in self.files() if not name.startswith("entry") and "/plugins/cache/" not in name}

    def forget_record(self, cargo):
        """Leave an installation as one made before there was a record."""
        (cargo / "share/waldo/installation.json").unlink()
        (cargo / ".crates.toml").write_text(
            '[v1]\n"waldo-service 0.1.0 (path+file:///checkout/crates/waldo-service)" = ["waldod"]\n')

    def test_an_upgrade_goes_where_waldo_is_from_any_shell(self):
        for recorded in (True, False):
            with self.subTest(recorded=recorded):
                place = self.root / f"places {recorded}"
                service, cargo = place / "unit/waldod.service", place / "cargo"
                socket = self.root / "entry/runtime/waldo/controller.sock"
                state = Path(self.env["HOME"]) / ".local/state/waldo/environment.json"
                codex = place / "codex"
                codex.mkdir(parents=True)
                result, _, _ = self.rehearsal_entry(agents=("codex", "agy"), canonical=True, settings={
                    "CODEX_HOME": str(codex), "XDG_CONFIG_HOME": str(place / "100% \"config\""), "WALDO_CARGO_INSTALL_ROOT": str(cargo),
                    "WALDO_PLUGIN_HOME": str(place / "plugin"), "WALDO_SERVICE_FILE": str(service),
                    "WALDO_MARKETPLACE": str(place / "market/.agents/plugins/marketplace.json"),
                    "WALDO_PROFILE_FILE": str(state), "WALDO_MODEL_IMAGE_MAX_EDGE": "800"})
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertNotIn("Upgrading", result.stdout)
                record = cargo / "share/waldo/installation.json"
                first, unit = json.loads(record.read_text()), service.read_text()
                if not recorded:
                    self.forget_record(cargo)
                before = self.installed_files()

                result, _, _ = self.rehearsal_entry(
                    agents=("codex", "agy"), canonical=True, managed_unit=service,
                    settings=self.another_shell() | {"CODEX_HOME": str(codex)})

                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn(f"Upgrading the Waldo in {cargo / 'bin'}.", result.stdout)
                self.assertNotIn("you gave", result.stdout)
                for name in ("WALDO_MODEL_IMAGE_MAX_EDGE=800", f"WALDO_SOCKET_PATH={socket}"):
                    self.assertIn(f"  - {name}\n", result.stdout)
                self.assertIn(f"Waldo stays with {first['environment']['XDG_CONFIG_HOME']}", result.stdout)
                self.assertFalse((self.root / "elsewhere").exists())
                after = self.installed_files()
                self.assertEqual(after - before, set() if recorded else {str(record.relative_to(self.root))})
                self.assertEqual(before - after, set())
                self.assertEqual(service.read_text(), unit)
                second = json.loads(record.read_text())
                for name in ("environment", "cargo_root", "plugin_home", "marketplace", "service_file", "profile_file",
                             "codex_home"):
                    self.assertEqual(second[name], first[name], name)
                state.unlink()

    def test_an_upgrade_reaches_the_agent_directories_waldo_is_in(self):
        result, _, _ = self.rehearsal_entry(agents=("claude", "codex"), canonical=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        home = Path(self.env["HOME"])
        codex = json.loads((home / ".cargo/share/waldo/installation.json").read_text())["codex_home"]
        other = self.root / "other"
        other.mkdir()
        result, _, _ = self.rehearsal_entry(
            agents=("claude", "codex"), canonical=True, managed_unit=home / ".config/systemd/user/waldod.service",
            settings=self.another_shell() | {"CODEX_HOME": str(other)})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(list(other.iterdir()), [])
        self.assertFalse((self.root / "elsewhere").exists())
        self.assertIn(f"This shell has CODEX_HOME as {other}. Waldo stays with {codex}.", result.stdout)
        self.assertIn(f"Waldo stays with {home / '.claude'}.", result.stdout)

    def test_settings_given_for_an_upgrade_win_and_what_they_move_is_told(self):
        home = Path(self.env["HOME"])
        for recorded in (True, False):
            with self.subTest(recorded=recorded):
                result, _, _ = self.rehearsal_entry(agents=("agy",), canonical=True, settings={
                    "WALDO_MODEL_IMAGE_MAX_EDGE": "800", "WALDO_MODEL_IMAGE_FORMAT": "png"})
                self.assertEqual(result.returncode, 0, result.stderr)
                usual = home / ".cargo"
                if not recorded:
                    self.forget_record(usual)
                cargo, plugin = self.root / "new cargo", self.root / "new plugin"
                result, _, _ = self.rehearsal_entry(
                    agents=("agy",), canonical=True, managed_unit=home / ".config/systemd/user/waldod.service",
                    settings=self.another_shell() | {
                        "WALDO_CARGO_INSTALL_ROOT": str(cargo), "WALDO_PLUGIN_HOME": str(plugin),
                        "WALDO_MODEL_IMAGE_MAX_EDGE": "", "WALDO_MODEL_IMAGE_FORMAT": "webp"})
                self.assertEqual(result.returncode, 0, result.stderr)
                for told in (f"the programs, from {usual} to {cargo}",
                             f"the plugin copy, from {home / '.local/share/waldo/plugins/waldo'} to {plugin}",
                             "until you run ./uninstall-local, which clears both",
                             "WALDO_MODEL_IMAGE_MAX_EDGE, from 800 to its default",
                             "WALDO_MODEL_IMAGE_FORMAT, from png to webp"):
                    self.assertIn(told, result.stdout)
                record = json.loads((cargo / "share/waldo/installation.json").read_text())
                self.assertNotIn("WALDO_MODEL_IMAGE_MAX_EDGE", record["environment"])
                self.assertTrue((usual / "bin/waldo").exists())

                removed = self.uninstall()
                self.assertEqual(removed.returncode, 0, removed.stderr)
                # Nothing it removed is also said to be left.
                self.assertNotIn("this installation's", removed.stdout)
                (usual / ".crates.toml").unlink(missing_ok=True)
                # Nothing shows who made the directories of an old installation.
                left = {name for name, content in self.files().items()
                        if ("waldo" in name.lower() or name.startswith("new")) and (recorded or content is not None)}
                self.assertEqual(left, set())

    def test_an_unreadable_record_stops_an_upgrade_before_anything_changes(self):
        record = Path(self.env["HOME"]) / ".cargo/share/waldo/installation.json"
        record.parent.mkdir(parents=True)
        record.write_text("not JSON")
        result, profile, _ = self.rehearsal_entry(canonical=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"{record}. Nothing was changed. Move it aside", result.stderr)
        self.assertIsNone(profile)
        self.assertFalse((self.root / "entry/builds").exists())
        removed = self.uninstall()
        self.assertEqual(removed.returncode, 1)
        self.assertEqual(record.read_text(), "not JSON")

    def test_another_origins_programs_are_not_taken_for_an_installation(self):
        # A package's service, say, whose directory is not the person's.
        packaged = self.root / "usr/bin/waldod"
        packaged.parent.mkdir(parents=True)
        packaged.touch()
        (self.root / "commands").mkdir()
        stub = self.root / "commands/systemctl"
        stub.write_text(f'#!{BASH}\necho "{{ path={packaged} ; argv[]={packaged} ; }}"\n')
        stub.chmod(0o755)
        found = self.successful_steps('find_installed\nprintf %s "$installed"',
                                      PATH=f"{stub.parent}:{os.environ['PATH']}")
        self.assertEqual(found, "{}")

    def test_uninstalling_a_rehearsal_leaves_the_real_installation_alone(self):
        real = Path(self.env["HOME"]) / ".cargo/share/waldo/installation.json"
        real.parent.mkdir(parents=True)
        real.write_text("{}")
        result, _, install_root = self.rehearsal_entry(agents=("codex", "agy"))
        self.assertEqual(result.returncode, 0, result.stderr)

        removed = self.uninstall()

        self.assertEqual(removed.returncode, 0, removed.stderr)
        self.assertEqual(real.read_text(), "{}")
        self.assertNotIn("service stopped", self.calls())
        self.assertIn(str(install_root), removed.stdout)
        for gone in ("cargo/bin/waldo", "cargo/share", "home/.agents", "home/.local", "home/.config", "state"):
            self.assertFalse((install_root / gone).exists(), gone)
        self.assertEqual(list((install_root / "home/.gemini/config/plugins").iterdir()), [])

    def test_a_directory_without_waldo_leaves_the_persons_own_as_it_was(self):
        usual, empty = Path(self.env["HOME"]) / ".cargo", self.root / "empty"
        for recorded in (True, False):
            with self.subTest(recorded=recorded):
                result, _, _ = self.rehearsal_entry(agents=("claude", "codex", "agy"), canonical=True)
                self.assertEqual(result.returncode, 0, result.stderr)
                if not recorded:
                    self.forget_record(usual)
                before = self.files()

                removed = self.uninstall(WALDO_CARGO_INSTALL_ROOT=str(empty))

                self.assertEqual(removed.returncode, 1, removed.stdout)
                self.assertIn(f"There is no Waldo in {empty}, so nothing was removed", removed.stderr)
                self.assertIn(f"There is one in {usual}.", removed.stderr)
                self.assertEqual(self.files(), before)
                self.assertTrue((self.root / "entry/unit").exists())
                self.assertNotIn("Removed", removed.stdout + removed.stderr)

        # The command it names removes that one.
        self.assertIn("\n  env -u WALDO_CARGO_INSTALL_ROOT ./uninstall-local\n", removed.stderr)
        self.assertEqual(self.uninstall().returncode, 0)
        (usual / ".crates.toml").unlink()
        again = self.uninstall(WALDO_CARGO_INSTALL_ROOT=str(empty))
        self.assertEqual(again.returncode, 0, again.stderr)
        self.assertNotIn("There is one", again.stderr)

    def test_an_unrecorded_waldo_whose_programs_have_gone_is_still_removed(self):
        cargo, home = self.root / "custom binaries", Path(self.env["HOME"])
        result, _, _ = self.rehearsal_entry(agents=("claude",), canonical=True, settings={
            "WALDO_CARGO_INSTALL_ROOT": str(cargo)})
        self.assertEqual(result.returncode, 0, result.stderr)
        # As a run leaves it that stopped once Cargo had removed the programs.
        shutil.rmtree(cargo)
        removed = self.uninstall(WALDO_CARGO_INSTALL_ROOT=str(cargo))
        self.assertEqual(removed.returncode, 0, removed.stderr)
        self.assertFalse((home / ".local/share/waldo/plugins/waldo").exists())

    def test_removing_the_waldo_an_upgrade_moved_from_leaves_the_one_in_use(self):
        home = Path(self.env["HOME"])
        earlier, present = home / ".cargo", self.root / "new cargo"
        unit = home / ".config/systemd/user/waldod.service"
        settings = {"WALDO_PROFILE_FILE": str(home / "environment.json")}
        agents = ("claude", "codex", "agy")
        result, _, _ = self.rehearsal_entry(agents=agents, canonical=True, settings=settings)
        self.assertEqual(result.returncode, 0, result.stderr)
        result, _, _ = self.rehearsal_entry(agents=agents, canonical=True, managed_unit=unit,
                                            settings=settings | {"WALDO_CARGO_INSTALL_ROOT": str(present)})
        self.assertEqual(result.returncode, 0, result.stderr)
        before = self.files()

        removed = self.uninstall(WALDO_CARGO_INSTALL_ROOT=str(earlier))

        self.assertEqual(removed.returncode, 0, removed.stderr)
        after = self.files()
        self.assertEqual({name for name in before.keys() - after.keys() if not name.startswith("home/.cargo")}, set())
        self.assertEqual({name: before[name] for name in after}, after)
        self.assertFalse((earlier / "bin/waldo").exists())
        self.assertNotIn("service stopped", self.calls())
        self.assertIn(f"Waldo's programs from {earlier / 'bin'}", removed.stdout)
        self.assertIn("the plugin copy of another Waldo", removed.stdout)

    def install_at(self, cargo, moved=True, **settings):
        """Install with the programs in a directory, over what is there."""
        home = Path(self.env["HOME"])
        result, _, _ = self.rehearsal_entry(
            agents=("claude", "codex", "agy"), canonical=True,
            managed_unit=home / ".config/systemd/user/waldod.service" if moved else None,
            settings={"WALDO_PROFILE_FILE": str(home / "environment.json"),
                      "WALDO_CARGO_INSTALL_ROOT": str(cargo)} | settings)
        self.assertEqual(result.returncode, 0, result.stderr)

    def assert_in_use_after(self, removed, before, gone):
        """Everything but what is in the directories named stands as it was."""
        self.assertEqual(removed.returncode, 0, removed.stderr)
        after = self.files()
        lost = {name for name in before.keys() - after.keys()
                if not any(
                    (self.root / name).is_relative_to(place) for place in gone)}
        self.assertEqual(lost, set())
        self.assertEqual({name: before[name] for name in after}, after)
        self.assertNotIn("service stopped", self.calls())
        self.assertTrue((self.root / "entry/unit").exists())

    def test_removing_a_place_waldo_moved_back_from_leaves_the_one_in_use(self):
        usual, other = Path(self.env["HOME"]) / ".cargo", self.root / "other cargo"
        self.install_at(usual, moved=False)
        self.install_at(other)
        self.install_at(usual)
        before = self.files()

        removed = self.uninstall(WALDO_CARGO_INSTALL_ROOT=str(other))

        self.assert_in_use_after(removed, before, [other])
        self.assertFalse(other.exists())
        self.assertIn(f"the Waldo in {usual}, and all it uses", removed.stdout)
        # The later one still takes every place with it.
        removed = self.uninstall()
        self.assertEqual(removed.returncode, 0, removed.stderr)
        self.assertFalse((usual / "bin/waldo").exists())

    def test_the_waldo_in_use_keeps_what_it_shares_with_a_place_it_moved_from(self):
        home = Path(self.env["HOME"])
        # Side by side, two plugin copies share Claude Code's marketplace too.
        for name in ("elsewhere/plugins/waldo", "home/.local/share/waldo/plugins/another"):
            with self.subTest(name):
                usual, other, plugin = home / ".cargo", self.root / "other cargo", self.root / name
                self.install_at(usual, moved=False)
                self.install_at(other, WALDO_PLUGIN_HOME=str(plugin), **(
                    {} if "another" in name else {"WALDO_MARKETPLACE_NAME": "workshop"}))
                before = self.files()

                removed = self.uninstall(WALDO_CARGO_INSTALL_ROOT=str(usual))

                self.assertEqual(removed.returncode, 0, removed.stderr)
                self.assertTrue((home / "environment.json").exists())
                self.assertFalse((home / ".local/share/waldo/plugins/waldo").exists())
                self.assertFalse((usual / "bin/waldo").exists())
                after = self.files()
                for place in (other, plugin, home / ".config", home / ".agents", home / ".gemini"):
                    under = str(place.relative_to(self.root))
                    self.assertEqual({path: content for path, content in after.items() if path.startswith(under)},
                                     {path: content for path, content in before.items() if path.startswith(under)})
                held = json.loads((home / ".claude-fixture.json").read_text())
                self.assertEqual(len(held["plugins"]), 1)
                self.assertIn(held["plugins"][0].split("@")[1], held["marketplaces"])
                self.assertEqual(self.uninstall().returncode, 0)
                self.assertFalse((home / "environment.json").exists())

    def test_a_removal_of_the_earlier_place_is_finished_without_the_one_in_use(self):
        usual, other = Path(self.env["HOME"]) / ".cargo", self.root / "other cargo"
        self.install_at(usual, moved=False)
        self.install_at(other)
        before = self.files()

        stopped = self.uninstall(WALDO_CARGO_INSTALL_ROOT=str(usual), FAIL_PROBE="cargo-uninstall")

        self.assertEqual(stopped.returncode, 1)
        again = shlex.split(next(line for line in stopped.stderr.splitlines() if line.endswith("./uninstall-local")))
        self.assertEqual(again, [f"WALDO_CARGO_INSTALL_ROOT={usual}", "./uninstall-local"])
        self.assert_in_use_after(self.uninstall(WALDO_CARGO_INSTALL_ROOT=str(usual)), before, [usual])
        self.assertFalse((usual / "bin/waldo").exists())

    def test_a_removal_cut_short_after_the_service_still_takes_the_earlier_place(self):
        usual, other = Path(self.env["HOME"]) / ".cargo", self.root / "other cargo"
        self.install_at(usual, moved=False)
        self.install_at(other)
        stopped = self.uninstall(FAIL_PROBE="cargo-uninstall")
        self.assertEqual(stopped.returncode, 1)
        self.assertFalse((self.root / "entry/unit").exists())

        finished = self.uninstall(WALDO_CARGO_INSTALL_ROOT=str(other))

        self.assertEqual(finished.returncode, 0, finished.stderr)
        for cargo in (usual, other):
            self.assertFalse((cargo / "bin/waldo").exists(), cargo)

    def test_a_rehearsal_never_takes_the_programs_of_another_waldo_for_its_own(self):
        usual = Path(self.env["HOME"]) / ".cargo"
        result, _, _ = self.rehearsal_entry(canonical=True, settings={
            "WALDO_PROFILE_FILE": str(Path(self.env["HOME"]) / "environment.json")})
        self.assertEqual(result.returncode, 0, result.stderr)
        for recorded in (True, False):
            with self.subTest(recorded=recorded):
                if not recorded:
                    self.forget_record(usual)
                before = self.files()
                refused, profile, install_root = self.rehearsal_entry(
                    settings={"WALDO_CARGO_INSTALL_ROOT": str(usual)})
                self.assertNotEqual(refused.returncode, 0)
                self.assertIn(f"{usual} holds a Waldo that is not part of the rehearsal in {install_root}", refused.stderr)
                self.assertIsNone(profile)
                self.assertFalse((self.root / "entry/builds").exists())

                result, _, install_root = self.rehearsal_entry()
                self.assertEqual(result.returncode, 0, result.stderr)
                removed = self.uninstall(WALDO_CARGO_INSTALL_ROOT=str(usual))
                self.assertEqual(removed.returncode, 1, removed.stdout)
                self.assertIn(f"{usual} does not hold the programs of the rehearsal in {install_root}", removed.stderr)
                self.assertIn(f"env -u WALDO_CARGO_INSTALL_ROOT WALDO_INSTALL_ROOT={install_root} ./uninstall-local",
                              removed.stderr)
                self.assertTrue((install_root / "cargo/bin/waldo").exists())
                self.assertEqual({name: content for name, content in self.files().items() if "operator-codex" not in name},
                                 {name: content for name, content in before.items() if "operator-codex" not in name})

    def test_a_rehearsal_with_a_cargo_directory_of_its_own_is_repeated_and_removed(self):
        cargo = self.root / "rehearsal binaries"
        for _ in range(2):
            result, _, _ = self.rehearsal_entry(settings={"WALDO_CARGO_INSTALL_ROOT": str(cargo)})
            self.assertEqual(result.returncode, 0, result.stderr)
        removed = self.uninstall(WALDO_CARGO_INSTALL_ROOT=str(cargo))
        self.assertEqual(removed.returncode, 0, removed.stderr)
        self.assertFalse(cargo.exists())

    def test_an_interrupted_upgrade_leaves_waldo_with_the_socket_its_service_serves(self):
        home = Path(self.env["HOME"])
        record = home / ".cargo/share/waldo/installation.json"
        unit = home / ".config/systemd/user/waldod.service"
        old, new = str(self.root / "old/controller.sock"), str(self.root / "new/controller.sock")
        for recorded in (True, False):
            with self.subTest(recorded=recorded):
                result, _, _ = self.rehearsal_entry(canonical=True, settings={"WALDO_SOCKET_PATH": old})
                self.assertEqual(result.returncode, 0, result.stderr)
                served = json.loads(record.read_text())["environment"]
                self.assertEqual(served["WALDO_SOCKET_PATH"], old)
                if not recorded:
                    self.forget_record(home / ".cargo")

                result, _, _ = self.rehearsal_entry(failure="build-waits", canonical=True, managed_unit=unit,
                                                    interrupt=True, settings={"WALDO_SOCKET_PATH": new})
                self.assertEqual(result.returncode, 130, result.stderr)
                self.assertIn(old, unit.read_text())
                self.assertEqual(json.loads(record.read_text())["environment"], served)

                # Run again as it says, it finishes the move it was given.
                result, _, _ = self.rehearsal_entry(canonical=True, managed_unit=unit,
                                                    settings={"WALDO_SOCKET_PATH": None})
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn(f"WALDO_SOCKET_PATH, from {old} to {new}", result.stdout)
                self.assertIn(new, unit.read_text())
                finished = json.loads(record.read_text())
                self.assertEqual(finished["environment"], served | {"WALDO_SOCKET_PATH": new})
                self.assertNotIn("next_environment", json.dumps(finished))

    def test_an_interruption_after_a_failed_agent_still_says_what_to_correct(self):
        result, profile, _ = self.rehearsal_entry(
            failure="claude-fails-agy-waits", agents=("claude", "agy"), interrupt=True)
        self.assertEqual(result.returncode, 130, result.stderr)
        for said in (result.stderr, profile["installation"]["diagnostic"]):
            self.assertNotIn("Nothing needs correcting", said)
            self.assertIn("interrupted during Antigravity CLI plugin installation and proof", said)
            self.assertIn("plugin installation and proof failed in Claude Code", said)
            self.assertIn("could not obtain the Claude Code version", said)

    def test_an_interrupted_removal_says_how_to_finish_it(self):
        cargo = self.root / "custom binaries"
        result, _, _ = self.rehearsal_entry(canonical=True, settings={"WALDO_CARGO_INSTALL_ROOT": str(cargo)})
        self.assertEqual(result.returncode, 0, result.stderr)

        stopped = self.uninstall(interrupt=True, FAIL_PROBE="removal-waits")

        self.assertEqual(stopped.returncode, 130, stopped.stderr)
        self.assertIn("Interrupted before all of Waldo was removed. Run this again to finish:\n", stopped.stderr)
        self.assertIn("  - the waldod service\n", stopped.stderr)
        again = shlex.split(next(line for line in stopped.stderr.splitlines() if line.endswith("./uninstall-local")))
        self.assertEqual(again, [f"WALDO_CARGO_INSTALL_ROOT={cargo}", "./uninstall-local"])
        finished = self.uninstall(WALDO_CARGO_INSTALL_ROOT=str(cargo))
        self.assertEqual(finished.returncode, 0, finished.stderr)
        self.assertFalse(cargo.exists())

    def test_an_agent_that_does_not_let_go_is_named_with_what_to_run(self):
        for commands, failure in ((("claude",), ""), ((), "claude-uninstall")):
            with self.subTest(failure=failure):
                result, _, _ = self.rehearsal_entry(agents=("claude",), canonical=True)
                self.assertEqual(result.returncode, 0, result.stderr)
                removed = self.uninstall(commands=commands, FAIL_PROBE=failure)
                self.assertEqual(removed.returncode, 1)
                self.assertIn("claude plugin uninstall waldo@waldo && claude plugin marketplace remove waldo",
                              removed.stderr)
                self.assertFalse((Path(self.env["HOME"]) / ".cargo/bin/waldo").exists())
                (Path(self.env["HOME"]) / ".claude-fixture.json").unlink()

    def test_a_service_that_does_not_stop_keeps_its_programs_until_the_next_try(self):
        result, _, _ = self.rehearsal_entry(agents=("agy",), canonical=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        waldod = Path(self.env["HOME"]) / ".cargo/bin/waldod"

        stopped = self.uninstall(FAIL_PROBE="service-stop")
        self.assertEqual(stopped.returncode, 1)
        self.assertIn("run this again:\n  ./uninstall-local\n", stopped.stderr)
        self.assertTrue(waldod.exists())

        finished = self.uninstall()
        self.assertEqual(finished.returncode, 0, finished.stderr)
        self.assertFalse(waldod.exists())

    def test_the_agents_own_directories_are_those_it_was_installed_into(self):
        other = self.root / "other"
        other.mkdir()
        elsewhere = {"CLAUDE_CONFIG_DIR": str(other), "CODEX_HOME": str(other)}
        for commands in ((), ("claude", "codex")):
            result, _, _ = self.rehearsal_entry(agents=("claude", "codex"), canonical=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            removed = self.uninstall(commands=commands, **elsewhere)
            if not commands:
                self.assertEqual(removed.returncode, 0, removed.stderr)
                for agent in ("Claude Code", "the Codex CLI"):
                    self.assertIn(f"the plugin from {agent}", removed.stdout)
                held = json.loads((Path(self.env["HOME"]) / ".claude-fixture.json").read_text())
                self.assertEqual(held, {"marketplaces": {}, "plugins": []})
        # Run in the same shell, the commands to finish by hand reach them too.
        self.assertIn("run: env -u CLAUDE_CONFIG_DIR claude plugin uninstall", removed.stderr)
        self.assertIn(f"run: CODEX_HOME={self.root / 'entry/operator-codex'} codex plugin remove", removed.stderr)

    def test_places_used_before_an_upgrade_are_cleared_too(self):
        def settings(name):
            place = self.root / name
            return {"WALDO_PLUGIN_HOME": str(place / "plugins/waldo"), "WALDO_MARKETPLACE_NAME": name,
                    "XDG_CONFIG_HOME": str(place / "config"),
                    "WALDO_PROFILE_FILE": str(place / "state/environment.json"),
                    "WALDO_SERVICE_FILE": str(place / "unit/waldod.service"),
                    "WALDO_MARKETPLACE": str(place / "market/.agents/plugins/marketplace.json")}
        for name in ("first", "second", "third"):
            result, _, _ = self.rehearsal_entry(agents=("claude",), canonical=True, settings=settings(name))
            self.assertEqual(result.returncode, 0, result.stderr)
        kept = self.root / "first/config/waldo/settings"
        kept.parent.mkdir(parents=True)
        kept.touch()

        removed = self.uninstall()

        self.assertEqual(removed.returncode, 0, removed.stderr)
        self.assertEqual([name for name in self.files() if name.startswith(("first", "second", "third"))],
                         ["first", "first/config", "first/config/waldo", "first/config/waldo/settings"])
        self.assertIn(str(kept), removed.stdout)
        self.assertEqual(removed.stdout.count("the plugin from Claude Code"), 1)
        held = json.loads((Path(self.env["HOME"]) / ".claude-fixture.json").read_text())
        self.assertEqual(held, {"marketplaces": {}, "plugins": []})

    def test_a_marketplace_reached_through_a_symlink_loses_the_link_made_in_it(self):
        real, alias, plugin = self.root / "real", self.root / "alias", self.root / "custom plugin"
        real.mkdir()
        alias.symlink_to(real)
        result, _, _ = self.rehearsal_entry(agents=("codex",), canonical=True, settings={
            "WALDO_PLUGIN_HOME": str(plugin), "WALDO_MARKETPLACE_NAME": "workshop",
            "WALDO_MARKETPLACE": str(alias / ".agents/plugins/marketplace.json")})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((real / ".agents/plugins/waldo-local").is_symlink())
        removed = self.uninstall()
        self.assertEqual(removed.returncode, 0, removed.stderr)
        self.assertEqual(list(real.iterdir()), [])

    def test_a_rehearsal_that_stops_is_tried_again_as_a_rehearsal(self):
        result, _, install_root = self.rehearsal_entry(agents=("codex",))
        self.assertEqual(result.returncode, 0, result.stderr)
        stopped = self.uninstall(commands=("codex",), FAIL_PROBE="cargo-uninstall")
        self.assertEqual(stopped.returncode, 1)
        self.assertIn(f"  WALDO_INSTALL_ROOT={install_root} ./uninstall-local\n", stopped.stderr)
        # A bare command would reach the person's own Codex.
        self.assertIn(f"CODEX_HOME={install_root / 'codex'} HOME={install_root / 'home'} codex plugin remove", stopped.stderr)

    def test_what_the_person_provided_for_waldo_stays_theirs(self):
        plugin, root = self.root / "provided", self.root / "market"
        plugin.mkdir()
        link = root / ".agents/plugins/waldo-local"
        link.parent.mkdir(parents=True)
        link.symlink_to(plugin)
        result, _, _ = self.rehearsal_entry(agents=("codex",), canonical=True, settings={
            "WALDO_PLUGIN_HOME": str(plugin), "WALDO_MARKETPLACE": str(link.with_name("marketplace.json"))})
        self.assertEqual(result.returncode, 0, result.stderr)
        # Codex now has another marketplace under the same name.
        other = self.root / "other"
        (other / ".agents/plugins").mkdir(parents=True)
        (other / ".agents/plugins/marketplace.json").write_text('{"name":"waldo","plugins":[]}')
        registered = self.root / "entry/operator-codex/marketplace-root"
        registered.write_text(str(other))

        removed = self.uninstall()

        self.assertEqual(removed.returncode, 0, removed.stderr)
        self.assertEqual(list(plugin.iterdir()), [])
        self.assertTrue(link.is_symlink())
        self.assertIn(str(link), removed.stdout)
        self.assertEqual(registered.read_text(), str(other))
        self.assertNotIn("codex plugin remove", self.calls())

    def test_without_cargo_only_programs_it_listed_are_removed(self):
        result, _, _ = self.rehearsal_entry(agents=(), canonical=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        cargo = Path(self.env["HOME"]) / ".cargo"
        (cargo / ".crates.toml").write_text(
            '[v1]\n"waldo-mcp 0.1.0 (path+file:///checkout/crates/waldo-mcp)" = ["waldo-mcp"]\n'
            '"waldo-service 0.1.0 (path+file:///checkout/crates/waldo-service)" = ["waldod"]\n')

        removed = self.uninstall(commands=("cargo",))

        self.assertEqual(removed.returncode, 0, removed.stderr)
        self.assertEqual([path.name for path in (cargo / "bin").iterdir()], ["waldo"])
        self.assertIn(f"{cargo / 'bin/waldo'}, which Cargo does not list", removed.stdout)

    def test_programs_kept_elsewhere_are_found_again_once_the_service_has_gone(self):
        cargo = self.root / "custom binaries"
        result, _, _ = self.rehearsal_entry(agents=("agy",), canonical=True, settings={
            "WALDO_CARGO_INSTALL_ROOT": str(cargo)})
        self.assertEqual(result.returncode, 0, result.stderr)

        stopped = self.uninstall(FAIL_PROBE="cargo-uninstall")
        self.assertEqual(stopped.returncode, 1)
        again = shlex.split(next(line for line in stopped.stderr.splitlines() if line.endswith("./uninstall-local")))
        self.assertEqual(again, [f"WALDO_CARGO_INSTALL_ROOT={cargo}", "./uninstall-local"])

        finished = self.uninstall(WALDO_CARGO_INSTALL_ROOT=str(cargo))
        self.assertEqual(finished.returncode, 0, finished.stderr)
        self.assertFalse((cargo / "bin/waldo").exists())

    def test_uninstalling_takes_no_arguments(self):
        # A record of the desktop, which a removal would take.
        installed = self.root / "installation/state/waldo/environment.json"
        installed.parent.mkdir(parents=True)
        installed.write_text('{"installation":{"mode":"redirected"}}')
        for arguments, status in ((("--help",), 0), (("--force",), 2)):
            refused = subprocess.run([BASH, str(REPO / "uninstall-local"), *arguments], text=True,
                                     capture_output=True, timeout=60,
                                     env=self.env | {"WALDO_INSTALL_ROOT": str(self.root / "installation")})
            self.assertEqual(refused.returncode, status)
            self.assertIn("Usage: ./uninstall-local", refused.stdout + refused.stderr)
        self.assertTrue(installed.exists())

    def test_the_programs_are_built_with_the_commit_they_come_from(self):
        result, profile, _ = self.rehearsal_entry(agents=())
        self.assertEqual(result.returncode, 0, result.stderr)
        built = (self.root / "entry/revision-waldo-cli").read_text()
        clean = profile["installation"]["source_tree_clean"]
        self.assertEqual(built, profile["installation"]["source_commit"][:12] + ("" if clean else "-modified"))

    def stub_commands(self, label, *names):
        """A PATH holding only executables of the given names."""
        stubs = self.root / f"stubs-{label}"
        stubs.mkdir()
        for name in names:
            stub = stubs / name
            stub.write_text("#!/bin/sh\nexit 0\n")
            stub.chmod(0o755)
        return str(stubs)

    def write_transcript(self, name, events):
        transcript = self.root / name
        transcript.write_text("".join(json.dumps(event) + "\n" for event in events))
        return transcript

    def candidate_plugin(self, name="candidate"):
        candidate = self.root / name
        for file, content in {
            ".claude-plugin/plugin.json": '{"name":"waldo","version":"0.1.0"}',
            ".codex-plugin/plugin.json": '{"name":"waldo","version":"0.1.0+codex.20261010120000"}',
            ".antigravity-plugin/plugin.json": '{"name":"waldo","version":"0.1.0+antigravity.20261010120000"}',
            "mcp_config.json": '{"mcpServers":{"waldo":{"command":"/candidate/waldo-mcp"}}}',
            ".mcp.json": '{"mcpServers":{"waldo":{"command":"/candidate/waldo-mcp"}}}',
            ".mcp.claude.json": '{"mcpServers":{"waldo":{"command":"/candidate/waldo-mcp"}}}',
            "skills/desktop-control/SKILL.md": "Candidate guidance.\n",
            "skills/desktop-control/references/detail.md": "Candidate detail.\n",
        }.items():
            path = candidate / file
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(content)
        return candidate

    def claude_summary(self, transcript, plugin_source="waldo@personal", candidate=None):
        """The summary the installer derives from a transcript, and whether it
        counts as proof."""
        output = self.successful_steps(
            f'summary="$(summarise_claude_turn {shlex.quote(str(transcript))} {shlex.quote(plugin_source)} '
            f'{PROOF_DESKTOP_ID} {shlex.quote(str(candidate or self.root / "candidate"))})"\n'
            'printf "%s\\n" "$summary"\n'
            'if claude_turn_proves "$summary"; then echo proves; else echo refuses; fi')
        summary_text, verdict = output.rsplit("\n", 2)[:2]
        return json.loads(summary_text), verdict == "proves"

    def test_required_commands_list_the_supported_agents_present_and_need_none(self):
        required = ("cargo", "git", "jq", "realpath", "rsync", "sha256sum", "systemctl", "timeout")
        for agents in (("claude",), ("codex",), ("agy",), ("claude", "codex", "agy")):
            with self.subTest(agents=agents):
                stubs = self.stub_commands("-".join(agents), *required, *agents)
                present = self.successful_steps(
                    f'PATH={shlex.quote(stubs)} require_commands\nprintf "%s\\n" "${{present_agents[@]}}"')
                self.assertEqual(present.split(), list(agents))
        none = self.stub_commands("none", *required)
        self.assertEqual(self.successful_steps(
            f'PATH={shlex.quote(none)} require_commands\nprintf "%s" "${{#present_agents[@]}}"'), "0")

    def test_binary_root_and_service_use_the_same_destination(self):
        destination = self.root / 'cargo root % $place'
        binary = destination / "bin/waldod"
        binary.parent.mkdir(parents=True)
        binary.write_text("#!/bin/sh\nexit 0\n")
        binary.chmod(0o755)
        service = self.root / "units/waldod.service"
        paths = self.successful_steps(
            'resolve_installation\nwrite_service_file\n'
            'printf "%s\\n" "$waldod_bin" "$waldo_bin" "$mcp_bin"',
            WALDO_CARGO_INSTALL_ROOT=str(destination), WALDO_SERVICE_FILE=str(service))
        self.assertEqual(paths.splitlines(), [str(destination / "bin" / name)
                                             for name in ("waldod", "waldo", "waldo-mcp")])
        unit = service.read_text()
        self.assertIn('ExecStart="' + str(binary).replace('"', '\\"')
                      .replace('%', '%%') + '"', unit)
        self.assertNotIn('Environment="WALDO_SOCKET_PATH=', unit)
        checked = subprocess.run(
            ["systemd-analyze", "--user", "--man=no", "--generators=no", "verify", str(service)],
            env=self.env, text=True, capture_output=True)
        self.assertEqual(checked.returncode, 0, checked.stderr)

    def test_service_carries_runtime_overrides_and_ignores_ambient_manager_settings(self):
        service = self.root / "units/waldod.service"
        socket = str(self.root / 'socket % " $name.sock')
        config = str(self.root / "config")
        self.successful_steps('resolve_installation\nwrite_service_file',
                              WALDO_SERVICE_FILE=str(service), WALDO_SOCKET_PATH=socket,
                              XDG_CONFIG_HOME=config, WALDO_CLIPBOARD_PASTE_CHORD="ctrl+shift+v")
        unit = service.read_text()
        self.assertIn('Environment="WALDO_CLIPBOARD_PASTE_CHORD=ctrl+shift+v"', unit)
        self.assertIn("UnsetEnvironment=WALDO_LEASE_IDLE_TIMEOUT_SECONDS", unit)
        self.assertIn('Environment="WALDO_SOCKET_PATH=' + socket.replace('"', '\\"')
                      .replace('%', '%%') + '"', unit)
        self.assertIn(f'Environment="XDG_CONFIG_HOME={config}"', unit)
        self.assertNotIn("--socket", unit)

    def test_rehearsal_exports_private_default_and_binary_path_to_proof(self):
        install_root = self.root / "rehearsal"
        runtime = self.root / "private-runtime"
        output = self.successful_steps('resolve_installation\nrun_codex env',
                                       WALDO_INSTALL_ROOT=str(install_root),
                                       WALDO_RUNTIME_DIR=str(runtime))
        environment = dict(line.split("=", 1) for line in output.splitlines())
        self.assertEqual(environment["WALDO_SOCKET_PATH"], str(runtime / "waldo/controller.sock"))
        self.assertEqual(environment["HOME"], str(install_root / "home"))
        self.assertEqual(environment["XDG_CONFIG_HOME"], str(install_root / "home/.config"))
        self.assertEqual(environment["PATH"].split(":", 1)[0], str(install_root / "cargo/bin"))
        socket = str(self.root / "override.sock")
        output = self.successful_steps('resolve_installation\nrun_codex env',
                                       WALDO_INSTALL_ROOT=str(install_root), WALDO_SOCKET_PATH=socket)
        self.assertIn(f"WALDO_SOCKET_PATH={socket}\n", output)

    def test_rehearsal_runs_claude_as_the_operator_with_the_candidate_binaries(self):
        install_root = self.root / "rehearsal"
        output = self.successful_steps('resolve_installation\nrun_claude env',
                                       WALDO_INSTALL_ROOT=str(install_root))
        environment = dict(line.split("=", 1) for line in output.splitlines())
        self.assertEqual(environment["HOME"], self.env["HOME"])
        self.assertEqual(environment["PATH"].split(":", 1)[0], str(install_root / "cargo/bin"))
        socket = Path(environment["WALDO_SOCKET_PATH"])
        self.assertEqual(socket.parent.parent.parent, Path(self.env["XDG_RUNTIME_DIR"]))
        self.assertTrue(socket.parent.parent.name.startswith("waldo-install-"), socket)
        self.assertEqual(socket.relative_to(socket.parent.parent), Path("waldo/controller.sock"))

    def test_codex_marketplace_takes_configured_identity_only_when_created(self):
        marketplace = Path(self.env["HOME"]) / ".agents/plugins/marketplace.json"
        configured = dict(WALDO_MARKETPLACE=str(marketplace), WALDO_MARKETPLACE_NAME="workshop",
                          WALDO_MARKETPLACE_OWNER='Workshop "Owner"')
        self.successful_steps('resolve_installation\nwrite_codex_marketplace', **configured)
        manifest = json.loads(marketplace.read_text())
        self.assertEqual(manifest["name"], "workshop")
        self.assertEqual(manifest["owner"], {"name": 'Workshop "Owner"'})
        self.assertEqual(manifest["interface"], {"displayName": "Personal"})
        self.assertEqual(manifest["plugins"][0]["source"]["path"], "./.local/share/waldo/plugins/waldo")

        marketplace.write_text('{"name":"old","owner":{"name":"Old Owner","email":"old@example.org"},"plugins":[]}')
        output = self.successful_steps('resolve_installation\nwrite_codex_marketplace\n'
                                       'printf "%s\\n" "$codex_marketplace_name"', **configured)
        self.assertEqual(output.strip(), "old")
        manifest = json.loads(marketplace.read_text())
        self.assertEqual(manifest["name"], "old")
        self.assertEqual(manifest["owner"], {"name": "Old Owner", "email": "old@example.org"})

    def test_created_marketplace_defaults_to_waldo_owned_by_the_installing_user(self):
        marketplace = Path(self.env["HOME"]) / ".agents/plugins/marketplace.json"
        self.successful_steps('resolve_installation\nwrite_codex_marketplace',
                              WALDO_MARKETPLACE=str(marketplace))
        manifest = json.loads(marketplace.read_text())
        self.assertEqual(manifest["name"], "waldo")
        self.assertEqual(manifest["owner"], {"name": subprocess.run(
            ["id", "-un"], text=True, capture_output=True, check=True).stdout.strip()})

    def test_claude_marketplace_keeps_other_plugins_and_replaces_waldo(self):
        plugin_home = self.root / "plugins/waldo"
        marketplace = self.root / "plugins/.claude-plugin/marketplace.json"
        marketplace.parent.mkdir(parents=True)
        other = {"name": "sentinel", "source": "./sentinel", "description": "unrelated"}
        marketplace.write_text(json.dumps({
            "name": "old", "owner": {"name": "Old Owner"}, "metadata": {"description": "kept"},
            "plugins": [other, {"name": "waldo", "source": "./stale", "stale": True}]}))
        self.successful_steps('resolve_installation\nwrite_claude_marketplace',
                              WALDO_PLUGIN_HOME=str(plugin_home),
                              WALDO_MARKETPLACE_NAME="workshop", WALDO_MARKETPLACE_OWNER="Workshop Owner")
        manifest = json.loads(marketplace.read_text())
        self.assertEqual(manifest["name"], "old")
        self.assertEqual(manifest["owner"], {"name": "Old Owner"})
        self.assertEqual(manifest["metadata"], {"description": "kept"})
        self.assertEqual(manifest["plugins"], [other, {"name": "waldo", "source": "./waldo"}])

    def test_marketplace_writer_fails_without_touching_a_malformed_manifest(self):
        # The writers may run where errexit is suspended, so a failed merge
        # must report failure itself and leave the manifest as it was.
        marketplace = self.root / "plugins/.claude-plugin/marketplace.json"
        marketplace.parent.mkdir(parents=True)
        marketplace.write_text("{not json")
        result = self.steps(
            f'claude_marketplace={shlex.quote(str(marketplace))}\n'
            'marketplace_owner=Operator\nclaude_marketplace_name=waldo\n'
            f'plugin_home={shlex.quote(str(self.root / "plugins/waldo"))}\n'
            'if write_claude_marketplace; then echo wrote; else echo refused; fi')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), "refused")
        self.assertEqual(marketplace.read_text(), "{not json")
        self.assertEqual(list(marketplace.parent.glob(".waldo-marketplace.*")), [])

    def test_claude_marketplace_is_created_beside_the_plugin_home(self):
        plugin_home = self.root / "elsewhere/waldo-candidate"
        self.successful_steps('resolve_installation\nwrite_claude_marketplace\n'
                              'printf "%s\\n" "$claude_marketplace_root"',
                              WALDO_PLUGIN_HOME=str(plugin_home))
        manifest = json.loads((self.root / "elsewhere/.claude-plugin/marketplace.json").read_text())
        self.assertEqual(manifest["name"], "waldo")
        self.assertEqual(manifest["plugins"], [{"name": "waldo", "source": "./waldo-candidate"}])

    def test_plugin_home_must_be_waldos_alone(self):
        home = Path(self.env["HOME"])
        unrelated = self.root / "unrelated"
        unrelated.mkdir()
        (unrelated / "keep.txt").write_text("not Waldo's")
        for label, destination in (("root", "/"), ("home", home), ("above home", home.parent),
                                   ("checkout", REPO), ("inside checkout", REPO / "plugins/waldo"),
                                   ("above checkout", REPO.parent), ("unrelated files", unrelated)):
            with self.subTest(destination=label):
                result = self.steps('resolve_installation\ninstall_plugin_copy',
                                    WALDO_PLUGIN_HOME=str(destination))
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("WALDO_PLUGIN_HOME", result.stderr)
        self.assertEqual((unrelated / "keep.txt").read_text(), "not Waldo's")
        self.assertEqual(sorted(path.name for path in unrelated.iterdir()), ["keep.txt"])

    def test_plugin_copy_replaces_an_earlier_copy(self):
        plugin_home = self.root / "plugins/waldo"
        self.successful_steps('resolve_installation\ninstall_plugin_copy',
                              WALDO_PLUGIN_HOME=str(plugin_home))
        (plugin_home / "stale.txt").write_text("from an older copy")
        self.successful_steps('resolve_installation\ninstall_plugin_copy',
                              WALDO_PLUGIN_HOME=str(plugin_home))
        self.assertFalse((plugin_home / "stale.txt").exists())

    def test_canonical_plugin_copy_lives_in_the_data_directory_without_overrides(self):
        plugin_home = Path(self.env["HOME"]) / ".local/share/waldo/plugins/waldo"
        self.successful_steps('resolve_installation\ninstall_plugin_copy')
        for name in (".mcp.json", ".mcp.claude.json", "mcp_config.json"):
            with self.subTest(manifest=name):
                server = json.loads((plugin_home / name).read_text())["mcpServers"]["waldo"]
                source = json.loads((REPO / "plugins/waldo" / name).read_text())["mcpServers"]["waldo"]
                self.assertEqual(server["env"], source.get("env", {}) | {
                    "XDG_CONFIG_HOME": str(Path(self.env["HOME"]) / ".config")})
        # The Antigravity CLI shows its model no larger picture in the call.
        self.assertEqual(server["env"]["WALDO_MODEL_IMAGE_MAX_BYTES"], "10240")

    def test_plugin_copy_names_the_resolved_binary_in_every_mcp_manifest(self):
        sources = {name: (REPO / "plugins/waldo" / name).read_bytes()
                   for name in (".mcp.json", ".mcp.claude.json", "mcp_config.json")}
        destination = self.root / 'cargo root " $place'
        install_root = self.root / "rehearsal"
        plugin_home = install_root / "home/.local/share/waldo/plugins/waldo"
        socket = str(self.root / "custom/controller.sock")
        self.successful_steps('resolve_installation\ninstall_plugin_copy',
                              WALDO_INSTALL_ROOT=str(install_root),
                              WALDO_CARGO_INSTALL_ROOT=str(destination),
                              WALDO_SOCKET_PATH=socket, WALDO_MODEL_IMAGE_MAX_EDGE="800",
                              WALDO_MODEL_IMAGE_FORMAT="png")
        for name, original in sources.items():
            with self.subTest(manifest=name):
                installed = json.loads((plugin_home / name).read_text())
                expected = json.loads(original)
                expected["mcpServers"]["waldo"]["command"] = str(destination / "bin/waldo-mcp")
                # The overrides the service receives travel with the server.
                # What a manifest sets for its own client stays beside them.
                expected["mcpServers"]["waldo"]["env"] = expected["mcpServers"]["waldo"].get("env", {}) | {
                    "WALDO_SOCKET_PATH": socket, "XDG_CONFIG_HOME": str(install_root / "home/.config"),
                    "WALDO_MODEL_IMAGE_MAX_EDGE": "800", "WALDO_MODEL_IMAGE_FORMAT": "png"}
                self.assertEqual(installed, expected)
                self.assertEqual((REPO / "plugins/waldo" / name).read_bytes(), original)
        for client in ("claude", "codex", "antigravity"):
            version = json.loads((plugin_home / f".{client}-plugin/plugin.json").read_text())["version"]
            self.assertRegex(version, rf"^0\.1\.0\+{client}\.\d{{14}}$")
        self.assertTrue((plugin_home / "skills/desktop-control/SKILL.md").is_file())

    def test_plugin_copy_carries_every_skill_file_as_the_repository_holds_it(self):
        plugin_home = self.root / "plugins/waldo"
        self.successful_steps('resolve_installation\ninstall_plugin_copy',
                              WALDO_PLUGIN_HOME=str(plugin_home))
        source = REPO / "plugins/waldo/skills"
        files = lambda root: {path.relative_to(root): path.read_bytes()
                              for path in root.rglob("*") if path.is_file()}
        repository = files(source)
        self.assertIn(Path("desktop-control/SKILL.md"), repository)
        self.assertEqual(files(plugin_home / "skills"), repository)

    def test_claude_turn_proof_needs_an_observe_result_with_a_delivered_image(self):
        candidate = self.candidate_plugin()
        loaded = self.root / "cached-candidate"
        shutil.copytree(candidate, loaded)
        events = [init_event("waldo@personal", str(loaded)),
                  tool_use("q1", QUERY_TOOL),
                  tool_result("q1", [{"type": "text", "text": "{\"type\":\"queried\"}"}]),
                  tool_use("o1", OBSERVE_TOOL),
                  tool_result("o1", [image_block(), {"type": "text", "text": "{}"}], observation(True)),
                  result_event("MCP_IMAGE_PROOF_OK")]
        summary, proves = self.claude_summary(self.write_transcript("proof.jsonl", events))
        self.assertTrue(proves, summary)
        self.assertEqual(summary, {"plugin_source": "waldo@personal", "plugins_loaded": 1,
                                   "plugin_paths": [str(loaded)], "plugin_versions": ["0.1.0"],
                                   "candidate_matches": True, "servers_connected": 1,
                                   "observe_calls": 1, "image_results": 1, "mutating_calls": 0,
                                   "completion_markers": 1})

    def test_claude_turn_proof_refuses_a_reply_without_the_tool_result(self):
        # The model's words are never the proof: a turn that claims success
        # with no Observe tool result, or with one carrying no image, or with
        # the plugin loaded from somewhere else, is refused.
        candidate = self.candidate_plugin()
        loaded = init_event("waldo@personal", str(candidate))
        cases = {
            "no observe call": [loaded, result_event("MCP_IMAGE_PROOF_OK")],
            "observe result without an image": [
                loaded, tool_use("o1", OBSERVE_TOOL),
                tool_result("o1", [{"type": "text", "text": "{}"}], observation(True)),
                result_event("MCP_IMAGE_PROOF_OK")],
            "image the observation did not deliver in-turn": [
                loaded, tool_use("o1", OBSERVE_TOOL),
                tool_result("o1", [image_block()], observation(False)),
                result_event("MCP_IMAGE_PROOF_OK")],
            "plugin loaded from another source": [
                init_event("waldo@inline", "/tmp/candidate"), tool_use("o1", OBSERVE_TOOL),
                tool_result("o1", [image_block()], observation(True)),
                result_event("MCP_IMAGE_PROOF_OK")],
            "mutating call": [
                loaded, tool_use("o1", OBSERVE_TOOL),
                tool_result("o1", [image_block()], observation(True)),
                tool_use("a1", "mcp__plugin_waldo_waldo__act"),
                tool_result("a1", [{"type": "text", "text": "denied"}]),
                result_event("MCP_IMAGE_PROOF_OK")],
        }
        for name, events in cases.items():
            with self.subTest(case=name):
                summary, proves = self.claude_summary(self.write_transcript("refused.jsonl", events))
                self.assertFalse(proves, summary)

    def test_claude_proof_requires_the_installers_private_desktop(self):
        candidate = self.candidate_plugin()
        for desktop_id in (LIVE_DESKTOP_ID, OTHER_DESKTOP_ID, None, NUMERIC_DESKTOP_ID):
            with self.subTest(desktop_id=desktop_id):
                events = [
                    init_event("waldo@personal", str(candidate)),
                    tool_use("o1", OBSERVE_TOOL),
                    tool_result("o1", [image_block()], observation(True, desktop_id)),
                    result_event("MCP_IMAGE_PROOF_OK"),
                ]
                summary, proves = self.claude_summary(self.write_transcript("private.jsonl", events))
                self.assertFalse(proves, summary)
                self.assertEqual(summary["image_results"], 0)

    def codex_proof_steps(self, candidate, cache_home, auth_source=None, probe="",
                          desktop_id=PROOF_DESKTOP_ID):
        proof = self.root / "proof"
        (proof / "cwd").mkdir(parents=True, exist_ok=True)
        transcript = self.write_transcript("codex-events.jsonl", [
            {"type": "item.completed", "item": {"type": "mcp_tool_call", "server": "waldo",
                "tool": "observe", "result": {"content": [
                    {"type": "image", "mimeType": "image/webp", "data": "UklGRg=="}],
                    "structuredContent": observation(True, desktop_id)}}},
            {"type": "item.completed", "item": {"type": "agent_message", "text": "MCP_IMAGE_PROOF_OK"}},
        ])
        script = (
            'resolve_installation\n'
            f'proof_desktop_id={PROOF_DESKTOP_ID}\n'
            'codex() { echo fixture-version; }\n'
            + ('codex() { return 43; }\n' if probe == 'version' else '')
            + ('sha256sum() { return 44; }\n' if probe == 'checksum' else '')
            + f'proof_dir={shlex.quote(str(proof))}\n'
            'run_codex() { if [[ "$2" == plugin ]]; then return 0; fi; '
            f'cat {shlex.quote(str(transcript))}; }}\n'
            'if codex_registration_and_proof; then verdict=proved; else verdict=refused; fi\n'
            'printf "%s\n%s\n%s\n" "$verdict" "$(jq -r \'.plugin_manifest.path // ""\' <<<"$agent_detail")" '
            '"$agent_diagnostic"'
        )
        return self.steps(script, WALDO_INSTALL_ROOT=str(self.root / "install"),
                          WALDO_PLUGIN_HOME=str(candidate), WALDO_CODEX_HOME=str(cache_home),
                          WALDO_CODEX_AUTH_SOURCE=str(auth_source or self.root / "auth.json"))

    def codex_cache(self, candidate, label="codex"):
        cache_home = self.root / label
        cache_home.mkdir()
        version = json.loads((candidate / ".codex-plugin/plugin.json").read_text())["version"]
        selected = cache_home / "plugins/cache/waldo/waldo" / version
        shutil.copytree(candidate, selected)
        (self.root / "auth.json").write_text('{"login":"fixture"}')
        return cache_home, selected

    def test_codex_metadata_failure_refuses_the_codex_step(self):
        candidate = self.candidate_plugin()
        for probe in ("version", "checksum"):
            with self.subTest(probe=probe):
                cache_home, _ = self.codex_cache(candidate, "codex-" + probe)
                result = self.codex_proof_steps(candidate, cache_home, probe=probe)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout.splitlines()[0], "refused", result.stdout)
                self.assertIn("could not", result.stdout.splitlines()[2])

    def test_relative_codex_auth_source_links_to_the_validated_file(self):
        candidate = self.candidate_plugin()
        cache_home, _ = self.codex_cache(candidate)
        # Relative to the directory the installer is run from, which is this
        # process's own, and not to the redirected home.
        source = os.path.relpath(self.root / "auth.json")
        result = self.codex_proof_steps(candidate, cache_home, source)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.splitlines()[0], "proved", result.stdout)
        link = cache_home / "auth.json"
        self.assertTrue(link.is_file(), f"validated login became a dangling link: {link.readlink()}")
        self.assertTrue(link.readlink().is_absolute(), link.readlink())
        self.assertEqual(link.read_bytes(), (self.root / "auth.json").read_bytes())

    def test_codex_cache_selects_the_candidate_even_when_it_sorts_first(self):
        candidate = self.candidate_plugin()
        cache_home, selected = self.codex_cache(candidate)
        stale = selected.parent / "0.1.0"
        shutil.copytree(candidate, stale)
        (stale / ".codex-plugin/plugin.json").write_text('{"name":"waldo","version":"0.1.0"}')
        result = self.codex_proof_steps(candidate, cache_home)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.splitlines()[0], "proved", result.stdout)
        self.assertEqual(Path(result.stdout.splitlines()[1]), selected / ".codex-plugin/plugin.json")

    def test_codex_proof_requires_the_installers_private_desktop(self):
        candidate = self.candidate_plugin()
        for index, desktop_id in enumerate((OTHER_DESKTOP_ID, None, NUMERIC_DESKTOP_ID)):
            with self.subTest(desktop_id=desktop_id):
                # A cache of its own: the proof links the login into the
                # cache and refuses to replace one already there.
                cache_home, _ = self.codex_cache(candidate, f"codex-desktop-{index}")
                result = self.codex_proof_steps(candidate, cache_home, desktop_id=desktop_id)
                self.assertEqual(result.returncode, 0, result.stderr)
                verdict, _, diagnostic = result.stdout.splitlines()
                self.assertEqual(verdict, "refused", result.stdout)
                self.assertIn("one MCP image from the private desktop", diagnostic)

    def test_codex_cache_refuses_missing_or_altered_candidate(self):
        for change in ("missing", "altered", "reference altered", "extra skill file"):
            with self.subTest(change=change):
                candidate = self.candidate_plugin()
                cache_home, selected = self.codex_cache(candidate, f"codex-{change.replace(' ', '-')}")
                manifest = selected / ".codex-plugin/plugin.json"
                if change == "missing":
                    manifest.unlink()
                elif change == "altered":
                    manifest.write_text('{"name":"waldo","version":"0.1.0"}')
                elif change == "reference altered":
                    (selected / "skills/desktop-control/references/detail.md").write_text("stale")
                else:
                    (selected / "skills/desktop-control/references/stale.md").write_text("stale")
                result = self.codex_proof_steps(candidate, cache_home)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout.splitlines()[0], "refused", result.stdout)
                self.assertTrue(result.stdout.splitlines()[2], result.stdout)
                shutil.rmtree(cache_home)

    def agy_summary(self, events):
        """The summary the installer derives from an Antigravity CLI
        transcript, and whether it counts as proof."""
        transcript = self.write_transcript("agy-events.jsonl", events)
        output = self.successful_steps(
            f'summary="$(summarise_agy_turn {shlex.quote(str(transcript))} {PROOF_DESKTOP_ID})"\n'
            'printf "%s\\n" "$summary"\n'
            'if agy_turn_proves "$summary"; then echo proves; else echo refuses; fi')
        summary_text, verdict = output.rsplit("\n", 2)[:2]
        return json.loads(summary_text), verdict == "proves"

    def saved_media(self, name="media_0.webp", content=WEBP_BYTES):
        path = self.root / "brain/steps" / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(content)
        return path

    def test_agy_turn_proof_needs_an_observe_result_with_a_saved_image(self):
        for name, content in (("media_0.webp", WEBP_BYTES), ("media_0.png", PNG_BYTES)):
            with self.subTest(name=name):
                media = self.saved_media(name, content)
                events = [agy_tool_step(2, "query", '{"type":"queried"}'),
                          agy_tool_step(3, "observe", None, state="ACTIVE"),
                          agy_tool_step(3, "observe", agy_observe_output(media)),
                          agy_result("MCP_IMAGE_PROOF_OK\n")]
                summary, proves = self.agy_summary(events)
                self.assertTrue(proves, summary)
                self.assertEqual(summary, {"observe_calls": 1, "image_paths": [str(media)], "mutating_calls": 0,
                                           "completion_markers": 1, "saved_images": 1})

    def test_agy_turn_proof_accepts_a_picture_delivered_in_parts(self):
        first, second = self.saved_media("media_0.webp"), self.saved_media("media_1.webp")
        output = "\n".join((json.dumps(observation(True)), 'Part 1 of 2: {"image_pixels":{}}',
                            f"[Resource offloaded to file://{first}]", 'Part 2 of 2: {"image_pixels":{}}',
                            f"[Resource offloaded to file://{second}]"))
        summary, proves = self.agy_summary([agy_tool_step(3, "observe", output),
                                            agy_result("MCP_IMAGE_PROOF_OK")])
        self.assertTrue(proves, summary)
        self.assertEqual(summary["saved_images"], 1)

    def test_agy_turn_proof_refuses_a_turn_without_an_image_of_the_proof_desktop(self):
        # As for Claude Code, the model's words are never the proof.
        media = self.saved_media()
        not_image = self.saved_media("media_1.webp", b"not an image")
        other_riff = self.saved_media("media_3.webp", b"RIFF" + bytes(4) + b"WAVEfmt " + bytes(16))
        signature_only = self.saved_media("media_2.png", b"\x89PNG\r\n\x1a\n" + bytes(16))
        observe = lambda output: [agy_tool_step(3, "observe", output), agy_result("MCP_IMAGE_PROOF_OK")]
        cases = {
            "no observe call": [agy_result("MCP_IMAGE_PROOF_OK")],
            "observe result without an image": observe(agy_observe_output(None)),
            "image file missing": observe(agy_observe_output(self.root / "brain/missing.png")),
            "image file not an image": observe(agy_observe_output(not_image)),
            "image file a RIFF that is not a WebP": observe(agy_observe_output(other_riff)),
            "image file a PNG signature and no header": observe(agy_observe_output(signature_only)),
            "image the observation did not deliver in-turn": observe(agy_observe_output(media, delivered=False)),
            "another desktop": observe(agy_observe_output(media, desktop_id=OTHER_DESKTOP_ID)),
            "no desktop": observe(agy_observe_output(media, desktop_id=None)),
            # Each of these has one Observe result that would prove on its
            # own, so it is refused only by the rule it names.
            "failed observe": [agy_tool_step(3, "observe", agy_observe_output(media), state="ERROR"),
                               agy_result("MCP_IMAGE_PROOF_OK")],
            "two observe calls": [agy_tool_step(3, "observe", agy_observe_output(media)),
                                  agy_tool_step(4, "observe", agy_observe_output(None)),
                                  agy_result("MCP_IMAGE_PROOF_OK")],
            "mutating call": [agy_tool_step(3, "observe", agy_observe_output(media)),
                              agy_tool_step(4, "act", "denied"), agy_result("MCP_IMAGE_PROOF_OK")],
            "no completion marker": [agy_tool_step(3, "observe", agy_observe_output(media)),
                                     agy_result("observe failed")],
        }
        for name, events in cases.items():
            with self.subTest(case=name):
                summary, proves = self.agy_summary(events)
                self.assertFalse(proves, summary)
                if name == "observe result without an image":
                    self.assertEqual(summary["image_paths"], [])
        other_server = agy_tool_step(3, "observe", agy_observe_output(media))
        other_server["step_update"]["tool_info"]["parameters"]["ServerName"] = "other_waldo"
        summary, proves = self.agy_summary([other_server, agy_result("MCP_IMAGE_PROOF_OK")])
        self.assertFalse(proves, summary)
        self.assertEqual(summary["observe_calls"], 0)

    def agy_proof_steps(self, candidate, listed=None, alter=None, install_status=0, login=True):
        """Run the Antigravity CLI step of a rehearsal with the CLI replaced:
        install copies the candidate into the rehearsal home, list reports
        `listed` (by default the installed copy, enabled), and the turn
        replays a transcript that proves."""
        installed = self.root / "install/home/.gemini/config/plugins/waldo"
        media = self.saved_media()
        transcript = self.write_transcript("agy-proof.jsonl", [
            agy_tool_step(3, "observe", agy_observe_output(media)), agy_result("MCP_IMAGE_PROOF_OK")])
        if listed is None:
            version = json.loads((candidate / ".antigravity-plugin/plugin.json").read_text())["version"]
            listed = [{"name": "waldo", "enabled": True, "version": version, "path": str(installed)}]
        login_file = self.root / "agy-login"
        if login:
            login_file.write_text("fixture login")
        script = (
            'resolve_installation\n'
            f'proof_desktop_id={PROOF_DESKTOP_ID}\n'
            'agy() { echo fixture-agy; }\n'
            f'proof_dir={shlex.quote(str(self.root / "proof"))}\n'
            'run_agy() {\n'
            '  case "$2 $3" in\n'
            f'    "plugin install") [[ {install_status} == 0 ]] || return {install_status}; '
            f'mkdir -p {shlex.quote(str(installed))} && cp -R "$4"/. {shlex.quote(str(installed))}'
            + (f' && echo altered > {shlex.quote(str(installed / alter))}' if alter else '') + ' ;;\n'
            f'    "plugin list") printf "%s" {shlex.quote(json.dumps(listed))} ;;\n'
            f'    *) cat {shlex.quote(str(transcript))} ;;\n'
            '  esac\n'
            '}\n'
            'if agy_registration_and_proof; then verdict=proved; else verdict=refused; fi\n'
            'printf "%s\\n%s\\n%s\\n" "$verdict" "$(jq -c . <<<"$agent_detail")" "$agent_diagnostic"\n'
            'printf "%s\\n" "${auth_links[@]}"'
        )
        (self.root / "proof/cwd").mkdir(parents=True, exist_ok=True)
        return self.steps(script, WALDO_INSTALL_ROOT=str(self.root / "install"),
                          WALDO_PLUGIN_HOME=str(candidate),
                          WALDO_ANTIGRAVITY_AUTH_SOURCE=str(login_file))

    def test_agy_step_installs_the_candidate_and_proves_it(self):
        candidate = self.candidate_plugin()
        result = self.agy_proof_steps(candidate)
        self.assertEqual(result.returncode, 0, result.stderr)
        verdict, detail, diagnostic, link = result.stdout.splitlines()
        self.assertEqual(verdict, "proved", diagnostic)
        manifest = self.root / "install/home/.gemini/config/plugins/waldo/.antigravity-plugin/plugin.json"
        self.assertEqual(json.loads(detail)["plugin_manifest"]["path"], str(manifest))
        # A rehearsal links the operator's login into its own home.
        self.assertEqual(Path(link), self.root / "install/home/.gemini/antigravity-cli/antigravity-oauth-token")
        self.assertEqual(Path(link).readlink(), self.root / "agy-login")

    def test_agy_step_refuses_an_installation_that_is_not_the_candidate(self):
        candidate = self.candidate_plugin()
        installed = str(self.root / "install/home/.gemini/config/plugins/waldo")
        cases = {
            "install failed": dict(install_status=3),
            "another version listed": dict(listed=[{"name": "waldo", "enabled": True, "version": "0.1.0",
                                                    "path": installed}]),
            "disabled": dict(listed=[{"name": "waldo", "enabled": False,
                                      "version": "0.1.0+antigravity.20261010120000", "path": installed}]),
            "manifest bytes differ": dict(alter=".antigravity-plugin/plugin.json"),
            "server bytes differ": dict(alter="mcp_config.json"),
            "skill bytes differ": dict(alter="skills/desktop-control/SKILL.md"),
            "reference bytes differ": dict(alter="skills/desktop-control/references/detail.md"),
            "extra skill file": dict(alter="skills/desktop-control/references/stale.md"),
            "no login to link": dict(login=False),
        }
        for name, change in cases.items():
            with self.subTest(case=name):
                # Each case starts clean, so one case's failure cannot decide the next.
                shutil.rmtree(self.root / "install", ignore_errors=True)
                (self.root / "agy-login").unlink(missing_ok=True)
                result = self.agy_proof_steps(candidate, **change)
                self.assertEqual(result.returncode, 0, result.stderr)
                verdict, _, diagnostic = result.stdout.splitlines()[:3]
                self.assertEqual(verdict, "refused", result.stdout)
                self.assertTrue(diagnostic, result.stdout)

    def test_claude_proof_refuses_stale_version_or_candidate_bytes(self):
        candidate = self.candidate_plugin()
        for change in ("version", ".claude-plugin/plugin.json", ".mcp.claude.json", ".mcp.json",
                       "skills/desktop-control/SKILL.md", "skills/desktop-control/references/detail.md",
                       "skills/desktop-control/references/stale.md", "missing path"):
            with self.subTest(change=change):
                loaded = self.root / ("loaded-" + change.replace("/", "-"))
                shutil.copytree(candidate, loaded)
                if change not in ("version", "missing path"):
                    (loaded / change).write_text("stale bytes")
                events = [init_event("waldo@personal", str(loaded),
                                     version="0.0.1" if change == "version" else "0.1.0"),
                          tool_use("o1", OBSERVE_TOOL),
                          tool_result("o1", [image_block()], observation(True)),
                          result_event("MCP_IMAGE_PROOF_OK")]
                if change == "missing path":
                    shutil.rmtree(loaded)
                summary, proves = self.claude_summary(self.write_transcript("stale.jsonl", events))
                self.assertFalse(proves, summary)
                if loaded.exists():
                    shutil.rmtree(loaded)

    def claude_registration_steps(self, registered="[]", failing="", **environment):
        """Run Claude Code's registration with the CLI replaced: marketplace
        list reports `registered`, and the subcommand named by `failing`
        fails. Prints the verdict, the diagnostic and the name registered."""
        script = (
            'resolve_installation\nagent_diagnostic=""\n'
            'claude() {\n'
            '  echo "$*" >> "$TMPDIR/claude-calls"\n'
            f'  if [[ "$1 $2 $3" == "plugin marketplace list" ]]; then printf "%s" {shlex.quote(registered)}; return; fi\n'
            f'  [[ -z {shlex.quote(failing)} || "$*" != {shlex.quote(failing)}* ]]\n'
            '}\n'
            'if claude_registration; then verdict=registered; else verdict=refused; fi\n'
            'printf "%s\\n%s\\n%s\\n" "$verdict" "$agent_diagnostic" "$claude_marketplace_name"')
        return self.successful_steps(script, WALDO_PLUGIN_HOME=str(self.root / "plugins/waldo"),
                                     **environment).splitlines()

    def test_claude_registration_checks_the_name_before_writing_the_marketplace(self):
        manifest = self.root / "plugins/.claude-plugin/marketplace.json"
        taken = json.dumps([{"name": "waldo", "installLocation": str(self.root / "elsewhere")}])
        verdict, diagnostic, _ = self.claude_registration_steps(registered=taken)
        self.assertEqual(verdict, "refused")
        self.assertIn("set WALDO_MARKETPLACE_NAME", diagnostic)
        # Nothing was written under the refused name, so the advised retry
        # takes the name it is given.
        self.assertFalse(manifest.exists())
        verdict, diagnostic, name = self.claude_registration_steps(
            registered=taken, WALDO_MARKETPLACE_NAME="workshop")
        self.assertEqual((verdict, name), ("registered", "workshop"), diagnostic)
        self.assertEqual(json.loads(manifest.read_text())["name"], "workshop")
        self.assertIn("plugin install waldo@workshop", (self.root / "claude-calls").read_text())

    def test_claude_collision_with_existing_manifest_names_a_working_retry(self):
        manifest = self.root / "plugins/.claude-plugin/marketplace.json"
        manifest.parent.mkdir(parents=True)
        manifest.write_text('{"name":"waldo","owner":{"name":"Operator"},"plugins":[]}')
        root = self.root / "registered"
        taken = json.dumps([{"name": "waldo", "installLocation": str(root)}])
        verdict, diagnostic, _ = self.claude_registration_steps(registered=taken, WALDO_MARKETPLACE_NAME="workshop")
        self.assertEqual(verdict, "refused")
        self.assertIn("Set WALDO_PLUGIN_HOME to a direct child of that root", diagnostic)
        self.assertIn(str(root), diagnostic)
        result = self.successful_steps(
            'resolve_installation\n'
            'claude() { if [[ "$*" == "plugin marketplace list --json" ]]; then printf "%s" "$REGISTERED"; fi; }\n'
            'claude_registration', REGISTERED=taken, WALDO_PLUGIN_HOME=str(root / "waldo"))
        self.assertEqual(result, "")
        self.assertTrue((root / ".claude-plugin/marketplace.json").exists())

    def test_claude_registration_names_the_command_that_failed(self):
        for failing in ("plugin install", "plugin update"):
            with self.subTest(failing=failing):
                verdict, diagnostic, _ = self.claude_registration_steps(failing=failing)
                self.assertEqual(verdict, "refused")
                self.assertEqual(diagnostic, f"claude {failing} waldo@waldo failed")

    def test_a_present_agents_corrupt_marketplace_is_refused_before_installing(self):
        plugin_home = self.root / "plugins/waldo"
        claude_manifest = plugin_home.parent / ".claude-plugin/marketplace.json"
        codex_manifest = self.root / "codex-marketplace.json"
        for manifest in (claude_manifest, codex_manifest):
            manifest.parent.mkdir(parents=True, exist_ok=True)
            manifest.write_text("{not json")
        settings = dict(WALDO_PLUGIN_HOME=str(plugin_home), WALDO_MARKETPLACE=str(codex_manifest))
        for agent, manifest in (("claude", claude_manifest), ("codex", codex_manifest)):
            with self.subTest(agent=agent):
                result = self.steps(
                    f'resolve_installation\npresent_agents=({agent} agy)\n'
                    'if check_agent_marketplaces; then echo accepted; else echo refused; fi', **settings)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout.strip(), "refused")
                self.assertIn(f"Could not read marketplace manifest: {manifest}", result.stderr)
                self.assertEqual(manifest.read_text(), "{not json")
        # An absent agent's marketplace is not read.
        absent = self.steps('resolve_installation\npresent_agents=(agy)\n'
                            'if check_agent_marketplaces; then echo accepted; else echo refused; fi', **settings)
        self.assertEqual(absent.stdout.strip(), "accepted", absent.stderr)

    def test_existing_marketplace_requires_a_name_made_entirely_of_allowed_characters(self):
        manifest = self.root / "marketplace.json"
        for name in ("team.tools", "team\n"):
            with self.subTest(name=name):
                original = json.dumps({"name": name, "plugins": []})
                manifest.write_text(original)
                result = self.steps(f'existing_marketplace_name {shlex.quote(str(manifest))}')
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("Restore a valid manifest or move it aside", result.stderr)
                self.assertEqual(manifest.read_text(), original)

    def test_empty_marketplace_is_left_untouched_and_names_a_recovery(self):
        manifest = Path(self.env["HOME"]) / ".agents/plugins/marketplace.json"
        manifest.parent.mkdir(parents=True)
        manifest.touch()
        result = self.steps("resolve_installation\npresent_agents=(codex)\ncheck_agent_marketplaces")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Restore a valid manifest or move it aside", result.stderr)
        self.assertEqual(manifest.read_bytes(), b"")

    def test_corrupt_codex_marketplace_refuses_the_codex_step_untouched(self):
        candidate = self.candidate_plugin()
        cache_home, _ = self.codex_cache(candidate)
        manifest = self.root / "install/home/.agents/plugins/marketplace.json"
        manifest.parent.mkdir(parents=True)
        manifest.write_text("{not json")
        result = self.codex_proof_steps(candidate, cache_home)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.splitlines()[0], "refused", result.stdout)
        self.assertIn(f"could not read or write the Codex marketplace {manifest}", result.stdout)
        self.assertEqual(manifest.read_text(), "{not json")

    def test_interrupted_marketplace_write_leaves_original_bytes(self):
        manifest = Path(self.env["HOME"]) / ".agents/plugins/marketplace.json"
        manifest.parent.mkdir(parents=True)
        original = '{"name":"shared","plugins":[{"name":"sentinel","source":"./sentinel"}]}\n'
        manifest.write_text(original)
        stubs = self.root / "write-failure"
        stubs.mkdir()
        # Interrupt a destination write through the OS file-size limit. A
        # rename is interrupted before it starts; no stub invents damage.
        install = stubs / "install"
        install.write_text(
            '#!/usr/bin/env python3\nimport os, resource, sys\n'
            f'if sys.argv[-1] == {str(manifest)!r}:\n'
            '    resource.setrlimit(resource.RLIMIT_FSIZE, (10, 10))\n'
            f'os.execv({shutil.which("install")!r}, ["install", *sys.argv[1:]])\n')
        install.chmod(0o755)
        move = stubs / "mv"
        move.write_text('#!/bin/sh\nkill -TERM "$PPID"\nexit 1\n')
        move.chmod(0o755)
        result = self.steps('resolve_installation\nwrite_codex_marketplace',
                            WALDO_MARKETPLACE=str(manifest), PATH=f"{stubs}:{self.env['PATH']}")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(manifest.read_text(), original)
        temporary = list(manifest.parent.glob(".waldo-marketplace.*"))
        self.assertEqual(len(temporary), 1)
        merged = json.loads(temporary[0].read_text())
        self.assertEqual(merged["plugins"][0], {"name": "sentinel", "source": "./sentinel"})
        self.assertEqual(merged["plugins"][1]["name"], "waldo")

    @unittest.skipUnless(SESSION, "needs the Niri session to answer the readiness query")
    def test_readiness_queries_real_controller_via_environment_and_settings_file(self):
        binaries = readiness_binaries()
        for source in ("environment", "file"):
            with self.subTest(source=source):
                socket = self.root / f"{source}/controller.sock"
                socket.parent.mkdir(mode=0o700)
                config = self.root / f"{source}-config"
                (config / "waldo").mkdir(parents=True)
                environment = self.env | {"XDG_CONFIG_HOME": str(config)}
                if source == "environment":
                    environment["WALDO_SOCKET_PATH"] = str(socket)
                    (config / "waldo/settings").write_text(
                        f"WALDO_SOCKET_PATH={self.root}/wrong.sock\n")
                else:
                    (config / "waldo/settings").write_text(f"WALDO_SOCKET_PATH={socket}\n")
                with open(self.root / f"{source}-daemon.log", "w") as log:
                    controller = subprocess.Popen([str(binaries["waldod"])], env=environment,
                                                  stdout=log, stderr=log)
                    try:
                        deadline = time.monotonic() + 30
                        while not socket.exists() and controller.poll() is None and time.monotonic() < deadline:
                            time.sleep(0.01)
                        self.assertTrue(socket.is_socket(), "real controller did not bind the test socket")
                        query = self.root / f"{source}-query.json"
                        result = self.steps(
                            f'resolve_installation\nwaldo_bin={shlex.quote(str(binaries["waldo"]))}\n'
                            f'wait_for_controller {shlex.quote(str(query))}', **environment)
                        self.assertEqual(result.returncode, 0, result.stderr)
                        self.assertEqual(json.loads(query.read_text())["type"], "queried")
                        self.assertGreater(len(json.loads(query.read_text())["result"]["outputs"]), 0)
                        self.assertFalse((Path(self.env["XDG_RUNTIME_DIR"]) / "waldo/controller.sock").exists())
                    finally:
                        controller.terminate()
                        controller.wait(timeout=30)
                self.assertFalse(socket.exists(), "real controller left its socket behind")

    def test_backend_error_reply_is_not_readiness(self):
        binaries = readiness_binaries()
        socket = self.root / "error/controller.sock"
        socket.parent.mkdir(mode=0o700)
        environment = self.env | {"WALDO_SOCKET_PATH": str(socket),
                                  "WAYLAND_DISPLAY": str(self.root / "missing-wayland")}
        with open(self.root / "error-daemon.log", "w") as log:
            controller = subprocess.Popen([str(binaries["waldod"])], env=environment,
                                          stdout=log, stderr=log)
            try:
                deadline = time.monotonic() + 30
                while not socket.exists() and controller.poll() is None and time.monotonic() < deadline:
                    time.sleep(0.01)
                self.assertTrue(socket.is_socket(), "real controller did not bind the test socket")
                query = self.root / "error-query.json"
                result = self.steps(
                    f'resolve_installation\nwaldo_bin={shlex.quote(str(binaries["waldo"]))}\n'
                    f'wait_for_controller {shlex.quote(str(query))}', **environment)
                self.assertNotEqual(result.returncode, 0, "backend failure was accepted as readiness")
                self.assertEqual(json.loads(query.read_text())["type"], "error")
            finally:
                controller.terminate()
                controller.wait(timeout=30)
        self.assertFalse(socket.exists(), "real controller left its socket behind")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--binaries", type=Path)
    options, remaining = parser.parse_known_args()
    if options.binaries is not None:
        BINARIES = options.binaries.resolve()
    unittest.main(argv=[__file__, *remaining], verbosity=2)
