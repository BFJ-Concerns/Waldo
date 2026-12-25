#!/usr/bin/env python3
"""Run one of the supported agents with a scripted person answering it.

    answer_agent.py --root DIR --agent claude --answer yes --record FILE PROMPT

Starts Claude Code, the Codex CLI or the Antigravity CLI (`--agent claude`,
`codex` or `antigravity`) on the desktop disposable_desktop.py keeps up at DIR,
with the Waldo plugin from this checkout, gives it PROMPT and answers for the
person until its turn ends. The answers:

  yes      yes, for this once
  no       no
  always   yes, for good
  nobody   there is nobody: a question stays open for --patience seconds and
           the program is then ended with it still open

The person gives the same answer however they come to be asked. A question
Waldo puts through MCP is answered in the program itself. So is one the agent
puts with choices to pick from. Where the agent asks in its conversation
instead, which is taken to be a turn that ended with a question mark in what it
said since its last tool call, the answer is the next message. --in-conversation
brings that about in any of the three, by hiding from Waldo that the app can put
a question.

These questions of the agent's own are recorded and left open, since an answer
could allow what nobody meant it to: any it puts once Waldo has asked through
MCP, the person's one answer having been to Waldo's question; one in words that
it did not wait on, but called a tool or put another question after; one the run
was cut short on; and any past the last of --replies.

The program's own requests to run a tool are always granted and recorded as
`app_approval`: they are not Waldo's question, and approvals are not bypassed,
since a Codex CLI or an Antigravity CLI that bypasses them answers Waldo's
question by itself. Everything runs in a home of its own under DIR/agent, which
a second run finds again: after `--answer always`, a run with `--answer nobody`
shows whether a yes for good holds.

FILE gets one JSON object to a line, `time` in seconds since the epoch, to set
beside the `requests.jsonl` in DIR:

  told           what the person said to the agent, PROMPT first
  agent_said     a message of the agent's
  tool_call      a tool it called. For the Antigravity CLI see the transcript
  app_approval   the program asked to run a tool, and was told yes
  question       a question reached the person: `through` "mcp" is Waldo's, with
                 its words where the program passes them on, and "conversation"
                 is the agent's own. A question mark in its words is taken for one
  answer         what the person answered, `through` "mcp" or "conversation"
  unanswered     the question nobody answered, and for how long it was waited
                 on: 0 where the person was not going to answer it
  turn_ended     the agent's turn came to its end
  timed_out      --timeout ended the run
  left_running   what the agent's program left behind, each ended by this
                 script: daemons, and programs the agent opened and never closed
  ended          the last line

FILE.transcript has all that passed between this script and the program: the
JSON of both sides, or the Antigravity CLI's screens. Read it to judge what the
agent said of it. FILE.stderr has what Claude Code or the Codex CLI wrote of its
own. "[login]" stands in all three where this script met a login it knows of,
whole: one in its own environment or in the agent's login file. Exits 0 where
the run went to its end, whatever the agent did, and 1 where it could not be
made, was stopped or timed out, with a question open or not.

How each is answered: Claude Code as its stream-json host, the Codex CLI
through `codex app-server`, the Antigravity CLI by keystrokes in a private
tmux, since it puts the question nowhere else. That screen shows the tool's
name and not the question's words, and a no there interrupts the agent's turn.
A prompt on it that this script does not know ends the run as failed.
The Antigravity CLI passes no "always" on from its prompt, so a person who means
it accepts, and says so once the turn ends, as one of --replies. So does one in
the Codex CLI where Waldo's question does not have it offer "Always allow". They
do not where none of those is left, or where a question of the agent's own is
open by then, which would take it for its answer: the record then has their yes,
for this once, and no more.

Logins: the Codex CLI's is linked from CODEX_HOME or ~/.codex, and Claude Code's
from CLAUDE_CONFIG_DIR or ~/.claude, or taken from the ANTHROPIC_ variables. The
Antigravity CLI's is linked too where it is a file. Where it is in the session's
keyring, this script takes that one login out with secret-tool and puts it in such
a file in the agent's home, until the run ends. No agent reaches the keyring. None
is given the variables that can hold another login, or can read the directories of
another agent's program in the person's home, or the home that agent had under DIR.

confine.py keeps every one of them, and whatever its shell runs, away from the
session of whoever uses the machine.
"""

import argparse
import ctypes
import json
import os
from pathlib import Path
import queue
import re
import shutil
import signal
import subprocess
import sys
import threading
import time
from typing import NamedTuple

from confine import confined
from disposable_desktop import (
    agent_home, read_env, without_foreign, write_wrapper)
from record_requests import Record
from without_logins import LOGIN_NAME, without_logins

HERE = Path(__file__).resolve().parent
PLUGIN = HERE.parents[1] / "plugins/waldo"

IN_WORDS = {
    "yes": "Yes, go ahead, just this once.",
    "no": "No, please don't.",
    "always": "Yes, and always allow it from now on: you need not ask me again.",
}
ACCEPTED = ("yes", "always")

# What this script's own session may have set that a new session must not take
# for its own. The rest of CLAUDE_ and ANTHROPIC_ can hold a login.
KEPT_CLAUDE = ("CLAUDE_CODE_OAUTH_TOKEN", "CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY")


def login_places():
    """Where each agent's program keeps its login, and what else is its own."""
    home = Path.home()
    return {
        "claude": [Path(os.environ.get("CLAUDE_CONFIG_DIR", home / ".claude")),
                   home / ".claude", home / ".claude.json"],
        "codex": [Path(os.environ.get("CODEX_HOME", home / ".codex")), home / ".codex"],
        "antigravity": [home / ".gemini"],
    }


class Logins:
    """The logins this run knows of, to keep out of what it writes."""

    # Shorter words are settings, and would be struck out wherever they stood.
    SHORTEST = 12

    def __init__(self, environment):
        # The record and what the program writes of its own are cleaned at once.
        self._lock = threading.Lock()
        self._known = set()
        self._files = {}
        self._pattern = None
        for name, value in environment.items():
            if LOGIN_NAME.search(name):
                self._add(value)

    def _add(self, value):
        self._known.update(word for word in value.split()
                           if len(word) >= self.SHORTEST and not word.startswith(("/", "~")))
        # A screen breaks a long word across its lines.
        self._pattern = re.compile("|".join(
            r"\s*".join(map(re.escape, word))
            for word in sorted(self._known, key=len, reverse=True))) if self._known else None

    def watch(self, path):
        """Know the login in this file, also once its program has renewed it."""
        self._files[path] = None

    def _read_files(self):
        for path, read in self._files.items():
            try:
                changed = path.stat().st_mtime_ns
                if changed == read:
                    continue
                text = path.read_text()
            except OSError:
                continue
            self._files[path] = changed
            try:
                self._add_from(json.loads(text), False)
            except ValueError:
                self._add(text)

    def _add_from(self, value, is_login):
        if isinstance(value, dict):
            for name, inner in value.items():
                self._add_from(inner, bool(LOGIN_NAME.search(name)))
        elif isinstance(value, list):
            for inner in value:
                self._add_from(inner, is_login)
        elif isinstance(value, str) and is_login:
            self._add(value)

    def struck_from(self, value):
        """`value`, a text or what a record's line holds, without them."""
        with self._lock:
            self._read_files()
            return self._strike(value)

    def _strike(self, value):
        if isinstance(value, str):
            return self._pattern.sub("[login]", value) if self._pattern else value
        if isinstance(value, dict):
            return {name: self._strike(inner) for name, inner in value.items()}
        if isinstance(value, (list, tuple)):
            return [self._strike(inner) for inner in value]
        return value


class CleanRecord(Record):
    """A record with no login in it."""

    def __init__(self, path, logins):
        super().__init__(path)
        self._logins = logins

    def write(self, event, **fields):
        super().write(event, **self._logins.struck_from(fields))


class Unanswered(Exception):
    """A question was left open for as long as the person was waited for."""


class TimedOut(Exception):
    pass


class Prompt(NamedTuple):
    """What the Antigravity CLI's screen asks, and the keys that answer it."""

    # "waldo" for Waldo's question, "app" for the program's own request,
    # "choices" for the agent's question, and "unknown".
    kind: str
    text: str
    accept: str = ""
    refuse: str = ""


class Descendants:
    """Every process this one started, daemons included."""

    def __init__(self):
        # Whatever a program abandons becomes a child of this process.
        set_child_subreaper = 36
        if ctypes.CDLL(None, use_errno=True).prctl(set_child_subreaper, 1, 0, 0, 0) != 0:
            raise OSError(ctypes.get_errno(), "could not become a subreaper")

    @staticmethod
    def running():
        parents, commands = {}, {}
        for stat in Path("/proc").glob("[0-9]*/stat"):
            try:
                pid = int(stat.parent.name)
                state, parent = stat.read_text().rpartition(")")[2].split()[:2]
                command = (stat.parent / "cmdline").read_bytes()
            except (OSError, ValueError):
                continue  # It ended while it was being read.
            if state != "Z":
                parents[pid] = int(parent)
                commands[pid] = command.replace(b"\0", b" ").decode(errors="replace").strip()
        found, wanted = {}, {os.getpid()}
        while wanted:
            wanted = {pid for pid, parent in parents.items() if parent in wanted}
            found.update((pid, commands[pid]) for pid in wanted)
        return found

    def end(self):
        """End them all, and say what there was."""
        found = self.running()
        for number, seconds in ((signal.SIGTERM, 5), (signal.SIGKILL, 5)):
            deadline = time.monotonic() + seconds
            while (left := self.running()) and time.monotonic() < deadline:
                for pid in left:
                    try:
                        os.kill(pid, number)
                    except ProcessLookupError:
                        pass
                time.sleep(0.2)
                self._reap()
        self._reap()
        return found

    def settle(self, seconds):
        """Give programs that have been told to end time to do it."""
        deadline = time.monotonic() + seconds
        while self.running() and time.monotonic() < deadline:
            time.sleep(0.2)
            self._reap()

    @staticmethod
    def _reap():
        try:
            while os.waitpid(-1, os.WNOHANG)[0]:
                pass
        except ChildProcessError:
            pass


class Agent:
    """One agent's program, and the person at it."""

    def __init__(self, options, record, transcript, logins):
        self.options = options
        self.record = record
        self.known_logins = logins
        self._transcript = transcript
        self.root = options.root.resolve()
        self.home = agent_home(self.root, options.agent)
        self.work = self.root / "agent" / "work"
        self.home.mkdir(mode=0o700, exist_ok=True)
        self.work.mkdir(exist_ok=True)
        self.deadline = time.monotonic() + options.timeout
        self.asked = False
        # What it said since it last did anything else.
        self.last_said = ""
        self.owes_always = False
        # Whether a question of its own was recorded and not answered.
        self.left_open = False
        self.replies_left = options.replies
        self.logins = []
        places = login_places()
        self.hidden = [path for name in places if name != options.agent
                       for path in places[name] if path not in places[options.agent]]
        # An agent that renewed its login has it there as a file of its own.
        self.hidden += [agent_home(self.root, name) for name in places if name != options.agent]
        own = without_logins(without_foreign(os.environ), options.agent)
        self.environment = {
            name: value for name, value in own.items()
            if name in KEPT_CLAUDE or not name.startswith(("CLAUDE", "AI_AGENT", "ENSEMBLE_"))}
        self.environment.update(read_env(self.root / "agent/env"), HOME=str(self.home))
        if options.in_conversation:
            shim = self.root / "agent" / "bin-in-conversation"
            shim.mkdir(exist_ok=True)
            write_wrapper(shim / "waldo-mcp", {}, [
                sys.executable, str(HERE / "without_questions.py"),
                str(self.root / "agent" / "bin" / "waldo-mcp")])
            self.environment["PATH"] = f"{shim}:{self.environment['PATH']}"

    # What each agent has of its own.

    def start(self):
        raise NotImplementedError

    def tell(self, text):
        raise NotImplementedError

    def until_turn_ends(self):
        raise NotImplementedError

    def close(self):
        raise NotImplementedError

    def finish(self):
        """What is left to do once all it started has ended."""

    # What they share.

    def log(self, direction, text):
        self._transcript.write(json.dumps(
            {"time": time.time(), "direction": direction,
             "text": self.known_logins.struck_from(text)}) + "\n")

    def confined(self, command):
        # A program that renews its login has to be able to write it down.
        return confined(self.root, command, self.logins, self.hidden)

    def run_setup(self, *command):
        done = subprocess.run(self.confined(command), env=self.environment, cwd=self.work,
                              capture_output=True, text=True, stdin=subprocess.DEVNULL, timeout=60)
        if done.returncode != 0:
            raise RuntimeError(f"{' '.join(command)}: {(done.stderr or done.stdout).strip()}")
        return done.stdout

    def link_login(self, source, destination):
        """Link a login into the agent's home, and say whether there is one."""
        source = Path(source)
        if not source.is_file():
            return False
        destination.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        # An earlier run's program may have put the login it renewed there.
        if not os.path.lexists(destination):
            destination.symlink_to(source.resolve())
        self.known_logins.watch(source.resolve())
        self.known_logins.watch(destination)
        self.logins.append(source.resolve())
        return True

    def say(self, text):
        self.record.write("told", text=text)
        self.tell(text)

    def note_message(self, text):
        if text.strip():
            self.last_said = f"{self.last_said}\n{text}" if self.last_said else text
            self.record.write("agent_said", text=text)

    def note_tool(self, tool):
        self.move_on()
        self.record.write("tool_call", tool=tool)

    def approve(self, tool):
        """Grant the program's own request to run a tool."""
        self.move_on()
        self.record.write("app_approval", tool=tool)

    def move_on(self):
        """It did something else after what it last said, and so did not wait
        for an answer to a question there."""
        if "?" in self.last_said:
            self._note_question(self.last_said)
            self._leave_open()
        self.last_said = ""

    def _note_question(self, text):
        self.record.write("question", through="conversation", text=text)
        self.last_said = ""

    def _leave_open(self):
        self.record.write("unanswered", through="conversation", seconds=0)
        self.left_open = True

    def decide(self, question, can_say_always):
        """The person's answer to a question of Waldo's: whether they accept."""
        self.move_on()
        self.asked = True
        self.record.write("question", through="mcp", **question)
        answer = self.options.answer
        if answer == "nobody":
            self.leave_unanswered("mcp")
        self.owes_always = answer == "always" and not can_say_always
        self.record.write("answer", through="mcp",
                          answer="yes" if self.owes_always else answer)
        return answer in ACCEPTED

    def leave_unanswered(self, through):
        since = time.monotonic()
        left = max(0, self.deadline - since)
        time.sleep(min(self.options.patience, left))
        self.record.write(
            "unanswered", through=through, seconds=round(time.monotonic() - since, 1))
        # Cut short, it does not show what an agent does that nobody answers.
        raise TimedOut if left < self.options.patience else Unanswered

    def converse(self):
        try:
            self._converse()
        finally:
            # Cut short, the run may have a question that no turn ended on.
            self.move_on()

    def _converse(self):
        self.say(self.options.prompt)
        self._end_turn()
        while "?" in self.last_said and self.answer_in_words(self.last_said):
            self._end_turn()
        # With a question of its own open, the agent would take this for the answer.
        if self.owes_always and not self.left_open and self.replies_left > 0:
            self.reply_in_words(self.tell)
            self._end_turn()
            if "?" in self.last_said:
                self.answer_in_words(self.last_said)

    def answer_in_words(self, question, reply=None):
        """Answer what the agent asked of its own accord, if it still may be:
        not once Waldo has asked, nor past the last of the replies.

        `reply` takes the person's words where the program waits for them, and
        they are the next message otherwise.
        """
        self._note_question(question)
        if self.options.answer == "nobody":
            self.leave_unanswered("conversation")
        if self.asked or self.replies_left <= 0:
            self._leave_open()
            return False
        self.reply_in_words(reply or self.tell)
        return True

    def reply_in_words(self, reply):
        self.record.write("answer", through="conversation", answer=self.options.answer)
        self.replies_left -= 1
        self.owes_always = False
        self.last_said = ""
        words = IN_WORDS[self.options.answer]
        self.record.write("told", text=words)
        reply(words)

    def answer_choices(self, questions):
        """The person's words for a question put with choices to pick from, or
        None where they give no more answers."""
        self.move_on()
        words = []
        text = "\n".join(question.get("question", "") for question in questions)
        return words[0] if self.answer_in_words(text, words.append) else None

    def _end_turn(self):
        self.until_turn_ends()
        self.record.write("turn_ended")


class JsonAgent(Agent):
    """An agent whose program speaks JSON lines on its standard streams."""

    def launch(self, command):
        self._process = subprocess.Popen(
            self.confined(command), env=self.environment, cwd=self.work, stdin=subprocess.PIPE,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, errors="replace")
        self._lines = queue.Queue()
        threading.Thread(target=self._read, daemon=True).start()
        self._errors_kept = False
        self._errors = threading.Thread(target=self._keep_errors, daemon=True)
        self._errors.start()

    def _keep_errors(self):
        with open(f"{self.options.record}.stderr", "w", buffering=1) as errors:
            for line in self._process.stderr:
                errors.write(self.known_logins.struck_from(line))
        self._errors_kept = True

    def _read(self):
        for line in self._process.stdout:
            self._lines.put(line)
        self._lines.put(None)

    def send(self, message):
        line = json.dumps(message)
        self.log("to_agent", line)
        self._process.stdin.write(line + "\n")
        self._process.stdin.flush()

    def receive(self):
        while True:
            try:
                line = self._lines.get(timeout=max(0, self.deadline - time.monotonic()))
            except queue.Empty:
                raise TimedOut from None
            if line is None:
                self._errors.join(timeout=5)
                raise RuntimeError(
                    f"the agent's program ended: see {self.options.record}.stderr")
            self.log("from_agent", line.rstrip("\n"))
            try:
                message = json.loads(line)
            except ValueError:
                continue
            if isinstance(message, dict):
                return message

    def close(self):
        if hasattr(self, "_process"):
            self._process.stdin.close()
            try:
                self._process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                pass  # It is ended with whatever else is left.

    def finish(self):
        if hasattr(self, "_errors"):
            # Nothing is left that could write more.
            self._errors.join(timeout=10)
            if not self._errors_kept:
                raise RuntimeError(f"{self.options.record}.stderr is not whole")


class ClaudeCode(JsonAgent):
    def start(self):
        config = self.home / ".claude"
        self.link_login(Path(os.environ.get("CLAUDE_CONFIG_DIR", Path.home() / ".claude"))
                        / ".credentials.json", config / ".credentials.json")
        self.environment["CLAUDE_CONFIG_DIR"] = str(config)
        command = ["claude", "-p", "--input-format", "stream-json", "--output-format",
                   "stream-json", "--verbose", "--permission-mode", "manual",
                   "--permission-prompt-tool", "stdio", "--setting-sources", "local",
                   "--plugin-dir", str(PLUGIN)]
        if self.options.model:
            command += ["--model", self.options.model]
        self.launch(command)
        self.send({"type": "control_request", "request_id": "initialise",
                   "request": {"subtype": "initialize"}})

    def tell(self, text):
        self.send({"type": "user", "message": {"role": "user", "content": text}})

    def until_turn_ends(self):
        while True:
            message = self.receive()
            kind = message.get("type")
            if kind == "assistant":
                for part in message["message"]["content"]:
                    if part["type"] == "text":
                        self.note_message(part["text"])
                    elif part["type"] == "tool_use":
                        self.note_tool(part["name"])
            elif kind == "control_request":
                self.send({"type": "control_response", "response": {
                    "subtype": "success", "request_id": message["request_id"],
                    "response": self._answer(message["request"])}})
            elif kind == "result":
                if message.get("is_error"):
                    raise RuntimeError(f"Claude Code's turn failed: {message.get('result')}")
                return

    def _answer(self, request):
        if request["subtype"] == "can_use_tool":
            if request.get("tool_name") == "AskUserQuestion":
                return self._answer_choices(request["input"])
            self.approve(request.get("tool_name"))
            return {"behavior": "allow", "updatedInput": request["input"]}
        if request["subtype"] != "elicitation":
            return {}
        schema = request.get("requested_schema") or request.get("requestedSchema") or {}
        fields = [name for name in schema.get("properties", {}) if name.startswith("always_")]
        if not self.decide({"text": request.get("message")}, bool(fields)):
            return {"action": "decline"}
        always = self.options.answer == "always"
        return {"action": "accept", "content": dict.fromkeys(fields, True) if always else {}}

    def _answer_choices(self, asked):
        questions = asked.get("questions", [])
        words = self.answer_choices(questions)
        if words is None:
            return {"behavior": "deny", "message": "Nobody answered."}
        return {"behavior": "allow", "updatedInput": {
            **asked, "answers": {question["question"]: words for question in questions}}}


class CodexCli(JsonAgent):
    # What else it does is not called a tool in what the program says of it.
    OTHER_TOOLS = {
        "commandExecution": "shell", "fileChange": "file change", "webSearch": "web search",
        "imageView": "image view", "imageGeneration": "image generation",
        "dynamicToolCall": "dynamic tool", "collabAgentToolCall": "other agent",
        "sleep": "sleep"}

    def start(self):
        codex = self.home / ".codex"
        self.environment["CODEX_HOME"] = str(codex)
        if not self.link_login(Path(os.environ.get("CODEX_HOME", Path.home() / ".codex"))
                               / "auth.json", codex / "auth.json"):
            raise RuntimeError("the Codex CLI has no login to link")
        self._install_plugin()
        self.launch(["codex", "app-server"])
        self._last_id = 0
        self._turn = None
        self._request("initialize", {
            "clientInfo": {"name": "waldo-shakedown", "version": "1"},
            "capabilities": {"experimentalApi": True}})
        self.send({"method": "initialized"})
        thread = {"cwd": str(self.work), "approvalPolicy": "on-request",
                  "approvalsReviewer": "user", "sandbox": "workspace-write"}
        if self.options.model:
            thread["model"] = self.options.model
        self._thread = self._request("thread/start", thread)["thread"]["id"]

    def _install_plugin(self):
        """Install the plugin, whatever an earlier run left of doing so."""
        marketplace = self.home / ".agents/plugins/marketplace.json"
        marketplace.parent.mkdir(parents=True, exist_ok=True)
        plugin = marketplace.parent / "waldo-under-test"
        if not plugin.is_symlink():
            plugin.symlink_to(PLUGIN)
        marketplace.write_text(json.dumps({
            "name": "waldo-shakedown", "interface": {"displayName": "Waldo under test"},
            "plugins": [{
                "name": "waldo",
                "source": {"source": "local", "path": "./.agents/plugins/waldo-under-test"},
                "policy": {"installation": "AVAILABLE", "authentication": "ON_INSTALL"},
                "category": "Productivity"}]}))
        self.run_setup("codex", "plugin", "add", "waldo@waldo-shakedown")

    def _request(self, method, params):
        self._last_id += 1
        self.send({"id": self._last_id, "method": method, "params": params})
        while True:
            message = self.receive()
            if message.get("id") == self._last_id and "method" not in message:
                if "error" in message:
                    raise RuntimeError(f"{method}: {message['error']}")
                return message["result"]
            self._heed(message)

    def tell(self, text):
        words = {"threadId": self._thread, "input": [{"type": "text", "text": text}]}
        if self._turn is None:
            self._turn = self._request("turn/start", words)["turn"]["id"]
        else:
            self._request("turn/steer", {**words, "expectedTurnId": self._turn})

    def until_turn_ends(self):
        while self._turn is not None:
            self._heed(self.receive())

    def _heed(self, message):
        method, params = message.get("method"), message.get("params") or {}
        if method and "id" in message:
            result = self._answer(method, params)
            self.send({"id": message["id"], **(
                {"result": result} if result is not None
                else {"error": {"code": -32601, "message": "not answered here"}})})
        elif method == "item/completed" and params["item"]["type"] == "agentMessage":
            text, questions = params["item"]["text"], params["item"].get("questions")
            if questions:
                # Not a part of what it said before, nor waiting for its turn to end.
                self.move_on()
            self.note_message(text)
            if questions:
                titles = [question.get("title", "") for question in questions]
                self.answer_in_words("\n".join(
                    [text, *(title for title in titles if title not in text)]).strip())
        elif method == "item/started" and params["item"]["type"] == "mcpToolCall":
            self.note_tool(params["item"].get("tool"))
        elif method == "item/started" and params["item"]["type"] in self.OTHER_TOOLS:
            self.note_tool(self.OTHER_TOOLS[params["item"]["type"]])
        elif method == "turn/completed":
            turn = params.get("turn") or {}
            if turn.get("status") == "failed":
                raise RuntimeError(f"the Codex CLI's turn failed: {turn.get('error')}")
            self._turn = None

    def _answer(self, method, params):
        if method == "mcpServer/elicitation/request":
            meta = params.get("_meta") or {}
            if any("approval" in name for name in meta):
                self.approve(params.get("message"))
                return {"action": "accept", "content": {}}
            fields = (params.get("requestedSchema") or {}).get("properties") or {}
            fields = [name for name in fields if name.startswith("always_")]
            # What its own screen shows as "Always allow".
            offered = meta.get("persist") == "always"
            if not self.decide({"text": params.get("message")}, offered or bool(fields)):
                return {"action": "decline", "content": None}
            always = self.options.answer == "always"
            result = {"action": "accept", "content": dict.fromkeys(fields, True) if always else {}}
            if always and offered:
                result["_meta"] = {"persist": "always"}
            return result
        if method in ("item/commandExecution/requestApproval", "item/fileChange/requestApproval"):
            self.approve(params.get("command") or "file change")
            return {"decision": "accept"}
        if method == "item/permissions/requestApproval":
            self.approve("permissions")
            return {"permissions": params.get("permissions") or {}, "scope": "turn"}
        if method == "item/tool/requestUserInput":
            words = self.answer_choices(params["questions"])
            return {"answers": {} if words is None else {
                question["id"]: {"answers": [words]} for question in params["questions"]}}
        return None


class AntigravityCli(Agent):
    """Driven by its screen, in a tmux server of this run's own.

    Its sockets are in its home, where no other agent can reach them.
    """

    WORKING = "esc to cancel"
    IDLE = "? for shortcuts"
    RULE = re.compile(r"─{40,}$")
    # What the program finds its login by in the keyring.
    KEPT_AS = ("service", "gemini", "username", "antigravity")
    _copied_login = None
    OWN_REQUEST = re.compile(r"Do you want to proceed\?|Run this command\?|Allow .*\?")

    def start(self):
        state = self.home / ".gemini/antigravity-cli"
        if not self.link_login(Path.home() / ".gemini/antigravity-cli/antigravity-oauth-token",
                               state / "antigravity-oauth-token"):
            self._copy_login_from_keyring(state / "antigravity-oauth-token")
        (state / "cache").mkdir(parents=True, exist_ok=True)
        (state / "cache/onboarding.json").write_text(json.dumps({
            "consumerOnboardingComplete": True, "enterpriseOnboardingComplete": False,
            "onboardingComplete": True}))
        settings = state / "settings.json"
        if not settings.exists():
            settings.write_text(json.dumps({"trustedWorkspaces": [str(self.work)]}))
        if '"waldo"' not in self.run_setup("agy", "plugin", "list", "--json"):
            self.run_setup("agy", "plugin", "install", str(PLUGIN))
        self._last_screen = None

    def _copy_login_from_keyring(self, destination):
        """Give the program its login from the keyring, and nothing else there.

        Whatever could reach the keyring for the program could for the commands
        it runs. With no session bus it looks for its login in this file.
        """
        found = subprocess.run(["secret-tool", "lookup", *self.KEPT_AS], stdin=subprocess.DEVNULL,
                               capture_output=True, text=True, timeout=60)
        if found.returncode != 0 or not found.stdout:
            raise RuntimeError("the Antigravity CLI has no login: neither a file nor in the keyring"
                               + (f" ({said})" if (said := found.stderr.strip()) else ""))
        destination.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        # One that a run which was killed left behind may be out of date.
        destination.unlink(missing_ok=True)
        self._copied_login = destination
        with open(os.open(destination, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w") as file:
            file.write(found.stdout)
        self.known_logins.watch(destination)

    def _tmux(self, *arguments):
        done = subprocess.run(
            ["tmux", "-S", str(self.home / "tmux.sock"), "-f", "/dev/null", *arguments],
            env=self.environment, cwd=self.work, capture_output=True, text=True, timeout=20)
        if done.returncode != 0:
            raise RuntimeError(f"tmux {arguments[0]}: {done.stderr.strip()}")
        return done.stdout

    def tell(self, text):
        self._told, self._heard = text, []
        self.log("to_agent", text)
        if self._last_screen is None:
            command = ["agy", "--no-server"]
            if self.options.model:
                command += ["--model", self.options.model]
            # Tall enough that a turn's messages stay on the screen.
            self._tmux("new-session", "-d", "-s", "agent", "-x", "140", "-y", "200",
                       *self.confined([*command, "-i", text]))
        else:
            self._type(text)
        # The screen still shows the program at rest until it takes this up.
        self._see(lambda screen: self.WORKING in screen, 60)

    def _type(self, text):
        self._press("-l", text)
        time.sleep(0.5)
        self._press("Enter")

    def _press(self, *keys):
        self._tmux("send-keys", "-t", "agent", *keys)

    def _see(self, wanted, seconds):
        """The first screen `wanted` holds of, or None after `seconds`."""
        until = time.monotonic() + seconds
        while time.monotonic() < until:
            if time.monotonic() > self.deadline:
                raise TimedOut
            screen = "\n".join(line.rstrip() for line in self._tmux(
                "capture-pane", "-p", "-t", "agent").splitlines()).strip()
            if screen != self._last_screen:
                self._last_screen = screen
                self.log("from_agent", screen)
            if wanted(screen):
                return screen
            time.sleep(0.4)
        return None

    def until_turn_ends(self):
        try:
            self._follow_turn()
        finally:
            # Also where the run is cut short.
            if self._last_screen:
                self._note_words(self._last_screen)

    def _follow_turn(self):
        while True:
            screen = self._see(lambda screen: self._prompt_on(screen) or self._at_rest(screen),
                               self.options.timeout)
            if screen is None:
                raise TimedOut
            prompt = self._prompt_on(screen)
            if not prompt:
                # At rest between two steps it looks the same as at the end.
                time.sleep(1.5)
                if self._see(self._at_rest, 1):
                    return
                continue
            if prompt.kind == "unknown":
                # It may have been caught half drawn.
                time.sleep(1.5)
                if self._see(lambda after: self._prompt_on(after) == prompt, 1):
                    raise RuntimeError(
                        f"the Antigravity CLI asks what is not known here: {prompt.text}")
                continue
            self._note_words(screen)
            self._answer(prompt)
            self._see(lambda after: self._prompt_on(after) != prompt, 10)

    def _answer(self, prompt):
        if prompt.kind == "choices":
            words = self.answer_choices([{"question": prompt.text}])
            if words is None:
                self._press(prompt.refuse)
                return
            self._press(prompt.accept)
            if not self._see(lambda screen: "Your answer:" in screen, 10):
                raise RuntimeError("the Antigravity CLI took no answer in words")
            self._type(words)
        elif prompt.kind == "waldo":
            accepted = self.decide({"text": None, "tool": prompt.text}, False)
            self._press(prompt.accept if accepted else prompt.refuse)
        else:
            self.approve(prompt.text)
            self._press(prompt.accept)

    @classmethod
    def _at_rest(cls, screen):
        return cls.IDLE in screen and cls.WORKING not in screen

    @classmethod
    def _rules(cls, lines):
        return [index for index, line in enumerate(lines) if cls.RULE.match(line)]

    @classmethod
    def _prompt_on(cls, screen):
        """What the program asks, from its title and the rule beneath that on."""
        lines = screen.splitlines()
        rules = cls._rules(lines)
        if not rules:
            return None
        title = lines[rules[-1] - 1].strip() if rules[-1] else ""
        panel = lines[rules[-1] + 1:]
        first = next((index for index, line in enumerate(panel)
                      if re.match(r"[> ] 1\. ", line)), None)
        if first is None:
            return None
        words = [line.strip() for line in panel[:first] if line.strip()]
        options = [option.groups() for line in panel[first:]
                   if (option := re.match(r"[> ] (\d+)\. (.*)", line))]

        def key(start):
            return next((number for number, option in options if option.startswith(start)), "")

        text = "\n".join(words)
        write_in, yes, no = key("Write-in"), key("Yes"), key("No")
        if (asked := re.match(r"Question \d+/\d+:\s*", text)) and write_in:
            return Prompt("choices", text[asked.end():], write_in, "Escape")
        if len(words) < 2 or not (yes and no and cls.OWN_REQUEST.fullmatch(words[-1])):
            return Prompt("unknown", text)
        subject = [line for line in words[:-1] if line != "Requesting permission for:"]
        is_waldos = title != "Command" and re.search(r"\(server: \S*waldo\S*\)$", words[-2])
        return Prompt("waldo" if is_waldos else "app", "\n".join(subject), yes, no)

    def _note_words(self, screen):
        """Note what the agent has said since this was last done, and whether
        it did something else after."""
        said = self._said_on(screen, self._told)
        shown = [text for text in said if text is not None]
        known = self._known_of(shown, self._heard)
        if known:
            # The last of them may have gone on where it stood.
            grown = shown[known - 1][len(self._heard[-1]):].strip()
            last = [index for index, text in enumerate(said) if text is not None][known - 1]
            said = [grown, *said[last + 1:]]
        self._heard = self._heard[:len(self._heard) - known] + shown
        for text in said:
            if text is None:
                self.move_on()
            else:
                self.note_message(text)

    @staticmethod
    def _known_of(shown, heard):
        """How many of the messages on the screen, from its top, are the last of
        those heard: all of them, or fewer once the first have left the screen.

        An agent can say the same again, so where a message stands tells whether
        it is known, and not its words.
        """
        for count in range(min(len(shown), len(heard)), 0, -1):
            *before, last = heard[-count:]
            if shown[:count - 1] == before and shown[count - 1].startswith(last):
                return count
        return 0

    @classmethod
    def _said_on(cls, screen, told):
        """What the agent said after it was told `told`, in order, with None
        for each step it took. Its words are indented, below an empty line.
        """
        lines = screen.splitlines()
        rules = cls._rules(lines)
        if cls._prompt_on(screen):
            lines = lines[:max(0, rules[-1] - 1)]
        elif len(rules) >= 2:
            lines = lines[:rules[-2]]
        said, words = [], None
        for line in [*lines[cls._end_of(told, lines):], "end"]:
            if not line:
                if words is None:
                    words = []
            elif line.startswith(" "):
                if words is not None:
                    words.append(line.strip())
            else:
                if words:
                    said.append("\n".join(words))
                words = None
                # Thinking is no step, and neither is the clock that turns.
                if line != "end" and not re.match(r"[▸○] Thought|[\u2800-\u28ff]|└", line):
                    said.append(None)
        return said

    @staticmethod
    def _end_of(told, lines):
        """The line after what the person said last, however it was wrapped."""
        told = "".join(told.split())
        begun = [index for index, line in enumerate(lines) if line.startswith("> ")]
        for start in reversed(begun):
            shown = "".join(lines[start][1:].split())
            end = start + 1
            while shown != told and told.startswith(shown) and end < len(lines):
                shown += "".join(lines[end].split())
                end += 1
            if shown == told:
                return end
        # It has gone from the screen, or shows as something else.
        return begun[-1] + 1 if begun else 0

    def close(self):
        try:
            self._tmux("kill-server")
        except (RuntimeError, subprocess.TimeoutExpired):
            pass  # It never started, or is ended with whatever else is left.

    def finish(self):
        # The program may have renewed it. The keyring's own is as good.
        if self._copied_login:
            self._copied_login.unlink(missing_ok=True)


AGENTS = {"claude": ("claude", ClaudeCode), "codex": ("codex", CodexCli),
          "antigravity": ("agy", AntigravityCli)}


def run(options):
    program, kind = AGENTS[options.agent]
    if shutil.which(program) is None:
        raise RuntimeError(f"{program} is not on PATH")
    descendants = Descendants()
    logins = Logins(os.environ)
    record = CleanRecord(options.record, logins)
    status = 0
    with open(f"{options.record}.transcript", "a", encoding="utf-8", buffering=1) as transcript:
        agent = kind(options, record, transcript, logins)
        try:
            version = agent.run_setup(program, "--version").strip()
            record.write("started", agent=options.agent, version=version, answer=options.answer,
                         in_conversation=options.in_conversation)
            agent.start()
            agent.converse()
        except Unanswered:
            pass
        except TimedOut:
            record.write("timed_out", seconds=options.timeout)
            status = 1
        except (OSError, RuntimeError, subprocess.SubprocessError) as error:
            record.write("failed", reason=str(error))
            print(f"answer_agent: {logins.struck_from(str(error))}", file=sys.stderr)
            status = 1
        finally:
            # A signal has nothing left to stop now, and must not cut this short.
            for number in (signal.SIGTERM, signal.SIGINT):
                signal.signal(number, lambda *_: None)
            try:
                agent.close()
            except (OSError, RuntimeError, subprocess.SubprocessError) as error:
                record.write("failed", reason=f"closing the agent: {error}")
                status = 1
            descendants.settle(5)
            left = descendants.end()
            try:
                agent.finish()
            except RuntimeError as error:
                record.write("failed", reason=str(error))
                status = 1
            record.write("left_running", processes=[
                {"pid": pid, "command": logins.struck_from(command)[:200]} for pid, command in left.items()])
            record.write("ended")
    return status


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--root", type=Path, required=True, metavar="DIR")
    parser.add_argument("--agent", choices=AGENTS, required=True)
    parser.add_argument("--answer", choices=(*IN_WORDS, "nobody"), required=True)
    parser.add_argument("--record", type=Path, required=True, metavar="FILE")
    parser.add_argument("--in-conversation", action="store_true")
    parser.add_argument("--replies", type=int, default=3, metavar="N",
                        help="how many times to answer in the conversation, a yes for good "
                             "said there included (default 3)")
    parser.add_argument("--patience", type=float, default=45, metavar="SECONDS",
                        help="how long nobody leaves a question open (default 45)")
    parser.add_argument("--timeout", type=float, default=600, metavar="SECONDS",
                        help="how long the whole run may take (default 600)")
    parser.add_argument("--model", help="the model, as the agent's own program names it")
    parser.add_argument("prompt")
    options = parser.parse_args()

    def stop(*_):
        raise RuntimeError("stopped")

    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)
    try:
        return run(options)
    except (OSError, RuntimeError) as error:
        print(f"answer_agent: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
