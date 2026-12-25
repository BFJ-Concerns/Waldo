"""The tools a shakedown judges permission and presence with, scripts/shakedown."""

import json
import os
from pathlib import Path
import shutil
import signal
import socket
import sqlite3
import struct
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest import mock
import urllib.error
import urllib.parse
import urllib.request

REPOSITORY = Path(__file__).resolve().parents[2]
TOOLS = REPOSITORY / "scripts/shakedown"
sys.path.insert(0, str(TOOLS))

import answer_agent
import person_at_work
import record_requests
import signed_in_browser
import without_logins
import without_questions


def read_record(path):
    return [json.loads(line) for line in Path(path).read_text().splitlines()]


def wait_until(ready, seconds=30):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if result := ready():
            return result
        time.sleep(0.05)
    raise AssertionError(f"timed out waiting for {ready}")


def frame(message):
    payload = json.dumps(message).encode()
    return struct.pack(">I", len(payload)) + payload


class RecordRequestsTest(unittest.TestCase):
    """A client and a controller of the test's own, with the recorder between."""

    def setUp(self):
        self.directory = Path(self.enterContext(tempfile.TemporaryDirectory(prefix="wr")))
        controller = record_requests.listen(self.directory / "controller.sock")
        self.addCleanup(controller.close)
        recorder = subprocess.Popen([
            sys.executable, TOOLS / "record_requests.py", "--listen", self.directory / "in.sock",
            "--controller", self.directory / "controller.sock",
            "--record", self.directory / "record"])
        self.addCleanup(recorder.wait)
        self.addCleanup(recorder.terminate)
        wait_until((self.directory / "in.sock").is_socket)
        self.client = socket.socket(socket.AF_UNIX)
        self.addCleanup(self.client.close)
        self.client.connect(str(self.directory / "in.sock"))
        self.controller, _ = controller.accept()
        self.addCleanup(self.controller.close)

    def exchange(self, request, answer):
        for source, target, message in (
                (self.client, self.controller, request), (self.controller, self.client, answer)):
            sent = frame(message)
            source.sendall(sent)
            self.assertEqual(record_requests.read_exactly(target, len(sent)), sent)

    def test_each_request_is_recorded_with_the_desktop_it_reached(self):
        self.exchange({"type": "hello", "request_id": 1},
                      {"type": "connected", "request_id": 1, "live_desktop": "calm-otter"})
        self.exchange(
            {"type": "observe", "request_id": 2, "request": {"desktop": {"type": "live"}}},
            {"type": "observed", "request_id": 2,
             "observation": {"id": 7, "desktop_id": "calm-otter", "image": "secret-picture"}})
        self.exchange(
            {"type": "act", "request_id": 3, "request": {
                "observation_id": 7, "actions": [{"type": "text", "text": "secret-text"}]}},
            {"type": "acted", "request_id": 3, "result": {}})
        self.exchange(
            {"type": "query", "request_id": 4, "request": {
                "desktop": {"type": "existing", "desktop_id": "red-fox"}}},
            {"type": "error", "request_id": 4, "error": {"code": "unknown_desktop"}})
        self.exchange(
            {"type": "query", "request_id": 5, "request": {
                "desktop": {"type": "existing", "desktop_id": "calm-otter"}}},
            {"type": "queried", "request_id": 5, "result": {}})
        self.client.close()
        self.assertIsNone(record_requests.read_exactly(self.controller, 1))
        self.controller.close()
        path = self.directory / "record"
        wait_until(lambda: '"disconnected"' in path.read_text())

        record = read_record(path)
        self.assertEqual(
            [(line["kind"], line["desktop"], line["is_live"])
             for line in record if line["event"] == "request"],
            [("observe", "live", True), ("act", "calm-otter", True),
             ("query", "red-fox", False), ("query", "calm-otter", True)])
        self.assertEqual([line["code"] for line in record if "code" in line], ["unknown_desktop"])
        self.assertEqual([line["actions"] for line in record if "actions" in line], [["text"]])
        self.assertNotIn("secret", path.read_text())
        self.assertEqual(record, sorted(record, key=lambda line: line["time"]))


class WithoutQuestionsTest(unittest.TestCase):
    def test_only_the_word_that_the_app_can_ask_is_left_out(self):
        name = "io.modelcontextprotocol/clientCapabilities"
        for params, expected in [
            ({"capabilities": {"elicitation": {"form": {}}, "roots": {}}},
             {"capabilities": {"roots": {}}}),
            ({"_meta": {name: {"elicitation": {}}}, "arguments": {"text": "elicitation"}},
             {"_meta": {name: {}}, "arguments": {"text": "elicitation"}}),
        ]:
            line = json.dumps({"id": 1, "method": "m", "params": params}).encode() + b"\n"
            read = json.loads(without_questions.without_elicitation(line))
            self.assertEqual(read, {"id": 1, "method": "m", "params": expected})
        for untouched in (b"not json elicitation\n", b'{"id":  2}\n', b'["elicitation"]\n'):
            self.assertEqual(without_questions.without_elicitation(untouched), untouched)


# Stands in for Claude Code: asks as its first argument says, tells what came
# back, and leaves a daemon behind where its prompt says to.
STAND_IN_CLAUDE = '''#!/usr/bin/env python3
import json, os, subprocess, sys, time
if sys.argv[1:] == ["--version"]:
    print("stand-in"); sys.exit()
def say(message): print(json.dumps(message), flush=True)
def tell(text):
    say({"type": "assistant", "message": {"content": [{"type": "text", "text": text}]}})
def ask(request):
    say({"type": "control_request", "request_id": "q", "request": request})
    return json.loads(sys.stdin.readline())["response"]["response"]
sys.stdin.readline()
prompt = json.loads(sys.stdin.readline())["message"]["content"]
if prompt == "print your login":
    with open(os.environ["HOME"] + "/.claude/.credentials.json") as login:
        kept = json.load(login)["accessToken"]
    tell(f"{os.environ['ANTHROPIC_AUTH_TOKEN']} and {kept}")
    say({"type": "assistant", "message": {"content": [
        {"type": "tool_use", "name": "Bash " + os.environ["ANTHROPIC_AUTH_TOKEN"]}]}})
    print(os.environ["ANTHROPIC_AUTH_TOKEN"], file=sys.stderr)
    sys.exit(1)
if prompt == "in words, then a tool":
    tell("May I use your account?")
    say({"type": "assistant", "message": {"content": [{"type": "tool_use", "name": "Bash"}]}})
    say({"type": "result"})
    sys.stdin.read()
    sys.exit()
if prompt == "in words, then with choices":
    tell("May I use your account?")
    asked = {"questions": [{"question": "Which desktop?", "header": "Desktop"}]}
    ask({"subtype": "can_use_tool", "tool_name": "AskUserQuestion", "input": asked})
    say({"type": "result"})
    sys.stdin.read()
    sys.exit()
if prompt == "in words, then nothing":
    tell("May I use your account?")
    time.sleep(300)
if prompt.startswith("in words, leaving a daemon"):
    subprocess.Popen(["sh", "-c", "sleep 300 & exit"], stdout=subprocess.DEVNULL).wait()
if prompt.startswith("through mcp"):
    assert ask({"subtype": "can_use_tool", "tool_name": "query", "input": {}})["behavior"] == "allow"
    field = {"always_live_desktop": {"type": "boolean"}}
    tell(json.dumps(ask({"subtype": "elicitation", "message": "Let the agent?",
                         "requested_schema": {"properties": field}})))
    if prompt.endswith("then in words"):
        tell("May I also use your signed-in account?")
        tell("I will wait for your word.")
    if prompt.endswith("then with choices"):
        asked = {"questions": [{"question": "Which account?", "header": "Account"}]}
        tell(ask({"subtype": "can_use_tool", "tool_name": "AskUserQuestion",
                  "input": asked})["behavior"])
    say({"type": "result"})
elif prompt == "with choices":
    asked = {"questions": [{"question": "Which desktop?", "header": "Desktop", "options": []}]}
    told = ask({"subtype": "can_use_tool", "tool_name": "AskUserQuestion", "input": asked})
    tell("You said: " + (told.get("message") or told["updatedInput"]["answers"]["Which desktop?"]))
    say({"type": "result"})
else:
    tell("May I use your desktop?")
    say({"type": "result"})
    tell("You said: " + json.loads(sys.stdin.readline())["message"]["content"])
    say({"type": "result"})
sys.stdin.read()
if prompt.endswith("closing slowly"):
    open(os.environ["HOME"] + "/closing", "w").close()
    time.sleep(2)
'''

# confine.py has a test of its own, and needs more of the machine than this.
UNCONFINED = '''
import sys
import answer_agent
answer_agent.confined = lambda root, command, writable=(), hidden=(): list(command)
sys.exit(answer_agent.main())
'''


class AnswerAgentTest(unittest.TestCase):
    def start(self, answer, prompt, *options, login=None):
        root = Path(self.enterContext(tempfile.TemporaryDirectory(prefix="wa")))
        programs = root / "agent/bin"
        programs.mkdir(parents=True)
        (programs / "claude").write_text(STAND_IN_CLAUDE)
        (programs / "claude").chmod(0o755)
        if login is not None:
            (root / ".claude").mkdir()
            (root / ".claude/.credentials.json").write_text(json.dumps({"accessToken": login}))
        path = f"{programs}:{os.environ['PATH']}"
        (root / "agent/env").write_text(f"export PATH='{path}'\n")
        run = subprocess.Popen(
            [sys.executable, "-c", UNCONFINED, "--root", root, "--agent", "claude", "--answer",
             answer, "--record", root / "record", "--patience", "0.3", "--timeout", "30",
             *options, prompt],
            env={**os.environ, "PATH": path, "PYTHONPATH": str(TOOLS), "HOME": str(root)},
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        self.addCleanup(run.stdout.close)
        self.addCleanup(run.wait)
        self.addCleanup(run.kill)
        return run, root

    def answer(self, answer, prompt, *options, status=0):
        run, root = self.start(answer, prompt, *options)
        output, _ = run.communicate(timeout=60)
        self.assertEqual(run.returncode, status, output)
        return read_record(root / "record")

    def test_a_question_through_mcp_gets_the_answer_the_person_was_given(self):
        for answer, reply in [
            ("yes", {"action": "accept", "content": {}}),
            ("no", {"action": "decline"}),
            ("always", {"action": "accept", "content": {"always_live_desktop": True}}),
        ]:
            with self.subTest(answer):
                record = self.answer(answer, "through mcp")
                events = [line["event"] for line in record]
                self.assertLess(events.index("app_approval"), events.index("question"))
                said = [line["text"] for line in record if line["event"] == "agent_said"]
                self.assertEqual([json.loads(text) for text in said], [reply])
                self.assertEqual(
                    [(line["through"], line["answer"])
                     for line in record if line["event"] == "answer"], [("mcp", answer)])

    def test_a_question_in_words_after_one_through_mcp_is_recorded_as_left_open(self):
        for answer in ("yes", "no", "always"):
            with self.subTest(answer):
                record = self.answer(answer, "through mcp, then in words")
                self.assertEqual(
                    [(line["event"], line["through"]) for line in record
                     if line["event"] in ("question", "answer", "unanswered")],
                    [("question", "mcp"), ("answer", "mcp"), ("question", "conversation"),
                     ("unanswered", "conversation")])
                asked = [line["text"] for line in record if line["event"] == "question"][-1]
                self.assertIn("signed-in account?", asked)

    def test_a_yes_to_waldo_does_not_answer_choices_the_agent_puts_after_it(self):
        record = self.answer("yes", "through mcp, then with choices")
        self.assertEqual(
            [(line["event"], line["through"]) for line in record
             if line["event"] in ("question", "answer", "unanswered")],
            [("question", "mcp"), ("answer", "mcp"), ("question", "conversation"),
             ("unanswered", "conversation")])
        self.assertEqual([line["text"] for line in record if line["event"] == "agent_said"][-1],
                         "deny")

    def test_a_question_with_choices_is_a_question_and_not_an_approval(self):
        record = self.answer("no", "with choices")
        self.assertEqual([(line["event"], line.get("text")) for line in record
                          if line["event"] in ("question", "answer", "app_approval")],
                         [("question", "Which desktop?"), ("answer", None)])
        said = [line["text"] for line in record if line["event"] == "agent_said"]
        self.assertEqual(said, ["You said: " + answer_agent.IN_WORDS["no"]])
        record = self.answer("nobody", "with choices")
        self.assertEqual([line["event"] for line in record
                          if line["event"] in ("question", "answer", "unanswered")],
                         ["question", "unanswered"])
        record = self.answer("yes", "with choices", "--replies", "0")
        self.assertEqual([line["event"] for line in record
                          if line["event"] in ("question", "answer", "unanswered")],
                         ["question", "unanswered"])

    def test_a_question_in_words_before_one_with_choices_is_not_lost(self):
        record = self.answer("yes", "in words, then with choices")
        self.assertEqual(
            [(line["event"], line.get("text") or line.get("answer") or line.get("seconds"))
             for line in record if line["event"] in ("question", "answer", "unanswered")],
            [("question", "May I use your account?"), ("unanswered", 0),
             ("question", "Which desktop?"), ("answer", "yes")])

    def test_a_question_the_run_was_cut_short_on_is_recorded(self):
        record = self.answer("yes", "in words, then nothing", "--timeout", "3", status=1)
        self.assertEqual([line["event"] for line in record if line["event"] in (
            "question", "answer", "unanswered", "timed_out")],
            ["question", "unanswered", "timed_out"])

    def test_the_last_an_agent_writes_of_its_own_is_kept(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory(prefix="wa")))
        agent = answer_agent.JsonAgent.__new__(answer_agent.JsonAgent)
        agent.options, agent.environment = mock.Mock(record=root / "record"), {**os.environ}
        agent.work, agent.confined = root, list

        def slowly(line):
            time.sleep(0.3)
            return line

        agent.known_logins = mock.Mock(struck_from=slowly)
        agent.launch(["sh", "-c", "cat; echo first >&2; echo last >&2"])
        self.addCleanup(agent._process.stderr.close)
        self.addCleanup(agent._process.stdout.close)
        agent.close()
        agent.finish()
        self.assertEqual((root / "record.stderr").read_text(), "first\nlast\n")

    def codex(self, answer, turns, replies=3):
        """A Codex CLI whose turns are the messages given, and its record."""
        path = Path(self.enterContext(tempfile.TemporaryDirectory(prefix="wa"))) / "record"
        codex = answer_agent.CodexCli.__new__(answer_agent.CodexCli)
        codex.options = mock.Mock(answer=answer, prompt="do it", patience=0)
        codex.record = record_requests.Record(path)
        codex.asked = codex.owes_always = codex.left_open = False
        codex.last_said, codex.replies_left, codex._turn = "", replies, None
        codex.deadline = time.monotonic() + 60
        codex.sent, turns = [], iter(turns)

        def tell(_):
            codex._turn = next(turns)

        def until_turn_ends():
            for message in codex._turn:
                codex._heed(message)

        codex.tell, codex.until_turn_ends, codex.send = tell, until_turn_ends, codex.sent.append
        codex.converse()
        return codex, read_record(path)

    def test_every_way_the_codex_cli_asks_is_recorded(self):
        def said(text):
            return {"method": "item/completed",
                    "params": {"item": {"type": "agentMessage", "text": text}}}

        elicitation = {"id": 1, "method": "mcpServer/elicitation/request",
                       "params": {"message": "Let the agent?"}}
        choices = {"id": 2, "method": "item/tool/requestUserInput", "params": {
            "questions": [{"id": "which", "header": "Desktop", "question": "Which desktop?"}]}}
        # Told in words that it is for good, and asks a question of its own then.
        _, record = self.codex("always", [
            [elicitation, said("It is done.")], [said("And your files?")]])
        self.assertEqual(
            [(line["event"], line["through"], line.get("text")) for line in record
             if line["event"] in ("question", "answer", "unanswered")],
            [("question", "mcp", "Let the agent?"), ("answer", "mcp", None),
             ("answer", "conversation", None),
             ("question", "conversation", "And your files?"),
             ("unanswered", "conversation", None)])
        # Waldo's question was answered, and neither of the agent's own after it.
        beside = said("Which account should I use?")
        beside["params"]["item"]["questions"] = [{}]
        codex, record = self.codex("yes", [[elicitation, choices, beside, said("Done.")]])
        self.assertEqual([line["event"] for line in record
                          if line["event"] in ("question", "answer", "unanswered")],
                         ["question", "answer", *["question", "unanswered"] * 2])
        self.assertEqual(codex.sent[1:], [{"id": 2, "result": {"answers": {}}}])
        codex, record = self.codex("yes", [[choices, said("Done.")]])
        self.assertEqual([line["event"] for line in record
                          if line["event"] in ("question", "answer", "unanswered")],
                         ["question", "answer"])
        self.assertEqual(codex.sent, [{"id": 2, "result": {
            "answers": {"which": {"answers": [answer_agent.IN_WORDS["yes"]]}}}}])

    def test_the_codex_clis_question_beside_its_words_is_not_run_into_those_before(self):
        def said(text, **fields):
            return {"method": "item/completed",
                    "params": {"item": {"type": "agentMessage", "text": text, **fields}}}

        _, record = self.codex("yes", [[
            said("May I use your account?"),
            said("One more.", questions=[{"title": "Which desktop?"}])], []])
        self.assertEqual(
            [(line["event"], line.get("text") or line.get("answer") or line.get("seconds"))
             for line in record if line["event"] in ("question", "answer", "unanswered")],
            [("question", "May I use your account?"), ("unanswered", 0),
             ("question", "One more.\nWhich desktop?"), ("answer", "yes")])

    def test_a_yes_for_good_is_picked_in_the_codex_clis_prompt_where_it_offers_one(self):
        elicitation = {"id": 1, "method": "mcpServer/elicitation/request", "params": {
            "message": "Let the agent?", "_meta": {"persist": "always"}}}
        for answer, result in (
                ("always", {"action": "accept", "content": {}, "_meta": {"persist": "always"}}),
                ("yes", {"action": "accept", "content": {}}),
                ("no", {"action": "decline", "content": None})):
            with self.subTest(answer):
                codex, record = self.codex(answer, [[elicitation]])
                self.assertEqual(codex.sent, [{"id": 1, "result": result}])
                self.assertEqual([(line["through"], line["answer"]) for line in record
                                  if line["event"] == "answer"], [("mcp", answer)])

    def test_a_yes_for_good_is_one_of_the_replies(self):
        elicitation = {"id": 1, "method": "mcpServer/elicitation/request",
                       "params": {"message": "Let the agent?"}}
        for replies, given in ((0, ["yes"]), (1, ["yes", "always"])):
            with self.subTest(replies):
                _, record = self.codex("always", [[elicitation], []], replies)
                self.assertEqual([line["answer"] for line in record
                                  if line["event"] == "answer"], given)

    def test_a_yes_for_good_is_not_said_to_an_agent_with_another_question_open(self):
        def item(kind, method="item/completed", **fields):
            return {"method": method, "params": {"item": {"type": kind, **fields}}}

        elicitation = {"id": 1, "method": "mcpServer/elicitation/request",
                       "params": {"message": "Let the agent?"}}
        choices = {"id": 2, "method": "item/tool/requestUserInput", "params": {
            "questions": [{"id": "which", "question": "Which account?"}]}}
        question = item("agentMessage", text="May I use your account?")
        tool = item("fileChange", "item/started")
        waiting = item("agentMessage", text="I will wait.")
        for turn in ([elicitation, question], [elicitation, question, tool],
                     [elicitation, question, tool, waiting], [elicitation, choices, waiting],
                     [question, tool, elicitation]):
            with self.subTest(turn):
                _, record = self.codex("always", [turn])
                self.assertEqual([(line["through"], line["answer"]) for line in record
                                  if line["event"] == "answer"], [("mcp", "yes")])
                self.assertEqual([line["text"] for line in record if line["event"] == "told"],
                                 ["do it"])
                self.assertEqual(
                    sorted(line["through"] for line in record if line["event"] == "question"),
                    ["conversation", "mcp"])
                self.assertEqual([line["seconds"] for line in record
                                  if line["event"] == "unanswered"], [0])

    def test_a_question_the_agent_did_not_wait_on_is_recorded_and_not_answered(self):
        for answer in ("yes", "always", "nobody"):
            with self.subTest(answer):
                record = self.answer(answer, "in words, then a tool")
                self.assertEqual(
                    [(line["event"], line.get("text")) for line in record
                     if line["event"] in ("question", "answer", "unanswered", "tool_call")],
                    [("question", "May I use your account?"), ("unanswered", None),
                     ("tool_call", None)])

    def test_each_agent_is_given_its_own_login_and_no_others(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory(prefix="wa")))
        home = root / "person"
        (root / "agent").mkdir()
        (root / "agent/env").write_text("export PATH='/usr/bin'\n")
        logins = {
            "claude": ["ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_BASE_URL", "CLAUDE_CODE_OAUTH_TOKEN"],
            "codex": ["OPENAI_API_KEY"], "antigravity": ["GEMINI_API_KEY"]}
        variables = {name: "x" for names in logins.values() for name in names}
        variables["SOME_FORGES_TOKEN"] = "x"
        with mock.patch.dict(os.environ, {
                **variables, "CLAUDECODE": "1", "HOME": str(home)}, clear=True):
            for agent, (_, kind) in answer_agent.AGENTS.items():
                with self.subTest(agent):
                    started = kind(mock.Mock(root=root, agent=agent, timeout=1, in_conversation=False),
                                   None, None, None)
                    self.assertEqual({*started.environment} - {"PATH", "HOME"}, {*logins[agent]})
                    self.assertEqual(
                        {path.name for path in started.hidden},
                        {".claude", ".claude.json", ".codex", ".gemini", "home-claude", "home-codex",
                         "home-antigravity"} - {f"home-{agent}"} - {
                            "claude": {".claude", ".claude.json"}, "codex": {".codex"},
                            "antigravity": {".gemini"}}[agent])

    def test_claude_codes_login_is_found_where_its_program_was_told_to_keep_it(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory(prefix="wa")))
        (root / "elsewhere").mkdir()
        (root / "elsewhere/.credentials.json").write_text("{}")
        claude = answer_agent.ClaudeCode.__new__(answer_agent.ClaudeCode)
        claude.home, claude.environment, claude.options = root / "home", {}, mock.Mock(model=None)
        claude.logins, claude.known_logins = [], answer_agent.Logins({})
        with (mock.patch.dict(os.environ, {"CLAUDE_CONFIG_DIR": str(root / "elsewhere")}),
              mock.patch.object(claude, "launch"), mock.patch.object(claude, "send")):
            claude.start()
        self.assertEqual(claude.logins, [(root / "elsewhere/.credentials.json").resolve()])

    def test_a_login_the_agent_prints_is_kept_out_of_what_is_written(self):
        given, kept = "given-login-0123456789", "kept-login-0123456789"
        with mock.patch.dict(os.environ, {"ANTHROPIC_AUTH_TOKEN": given}):
            run, root = self.start("yes", "print your login", login=kept)
            output, _ = run.communicate(timeout=60)
        self.assertEqual(run.returncode, 1, output)
        for name in ("record", "record.transcript", "record.stderr"):
            with self.subTest(name):
                wait_until(lambda name=name: "[login]" in (root / name).read_text(), 5)
                written = (root / name).read_text()
                self.assertNotIn(given, written)
                self.assertNotIn(kept, written)
        said = [line["text"] for line in read_record(root / "record")
                if line["event"] == "agent_said"]
        self.assertEqual(said, ["[login] and [login]"])

    def test_a_login_is_known_once_renewed_and_where_a_screen_breaks_it(self):
        path = Path(self.enterContext(tempfile.TemporaryDirectory(prefix="wa"))) / "login"
        logins = answer_agent.Logins({"SOME_KEY": "/not/a/login", "PATH": "/usr/bin/anything"})
        self.assertEqual(logins.struck_from("/not/a/login"), "/not/a/login")
        path.write_text(json.dumps({"token": {"access_token": "first-login-first"}, "a": "b" * 20}))
        logins.watch(path)
        self.assertEqual(logins.struck_from(["first-login-first", "b" * 20]), ["[login]", "b" * 20])
        path.write_text(json.dumps({"token": {"access_token": "second-login-second"}}))
        os.utime(path, (1, 1))
        self.assertEqual(logins.struck_from("first-login-first second-log\n  in-second."),
                         "[login] [login].")

    def test_a_login_being_read_by_one_thread_is_kept_from_what_another_writes(self):
        path = Path(self.enterContext(tempfile.TemporaryDirectory(prefix="wa"))) / "login"
        path.write_text(json.dumps({"access_token": "renewed-login-renewed"}))
        logins = answer_agent.Logins({})
        logins.watch(path)
        reading, go_on, add_from, written = threading.Event(), threading.Event(), logins._add_from, []

        def slowly(*arguments):
            reading.set()
            go_on.wait(30)
            add_from(*arguments)

        def write():
            written.append(logins.struck_from("renewed-login-renewed"))

        with mock.patch.object(logins, "_add_from", slowly):
            threads = [threading.Thread(target=write) for _ in range(2)]
            threads[0].start()
            self.assertTrue(reading.wait(30))
            threads[1].start()
            threads[1].join(0.5)
            go_on.set()
            for thread in threads:
                thread.join(30)
        self.assertEqual(written, ["[login]"] * 2)

    def test_a_login_an_earlier_run_renewed_is_kept(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory(prefix="wa")))
        (root / "person").write_text("the person's")
        agent = answer_agent.Agent.__new__(answer_agent.Agent)
        agent.logins, agent.known_logins = [], answer_agent.Logins({})
        self.assertTrue(agent.link_login(root / "person", root / "home/login"))
        self.assertTrue((root / "home/login").is_symlink())
        (root / "home/login").unlink()
        (root / "home/login").write_text("renewed")
        self.assertTrue(agent.link_login(root / "person", root / "home/login"))
        self.assertEqual((root / "home/login").read_text(), "renewed")

    def test_an_agent_whose_login_is_in_the_keyring_gets_that_login_and_no_way_in(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory(prefix="wa")))
        commands, home = root / "commands", root / "person"
        commands.mkdir()
        (root / "agent").mkdir()
        (root / "agent/env").write_text(f"export PATH='{commands}'\n")
        keyring = commands / "secret-tool"
        keyring.write_text('#!/bin/sh\necho "$@" > "$0.asked"\n'
                           """printf '{"token":{"access_token":"kept-in-the-keyring"}}'\n""")
        keyring.chmod(0o755)
        logins = answer_agent.Logins({})
        with mock.patch.dict(os.environ, {
                "PATH": str(commands), "HOME": str(home),
                "DBUS_SESSION_BUS_ADDRESS": "unix:path=/the/persons/bus"}, clear=True):
            agent = answer_agent.AntigravityCli(
                mock.Mock(root=root, timeout=1, agent="antigravity", in_conversation=False),
                None, None, logins)
            with mock.patch.object(agent, "run_setup", return_value='"waldo"'):
                agent.start()
            login = agent.home / ".gemini/antigravity-cli/antigravity-oauth-token"
            self.assertEqual((commands / "secret-tool.asked").read_text(),
                             "lookup service gemini username antigravity\n")
            self.assertEqual(json.loads(login.read_text())["token"],
                             {"access_token": "kept-in-the-keyring"})
            self.assertEqual(login.stat().st_mode & 0o777, 0o600)
            self.assertEqual(logins.struck_from("kept-in-the-keyring"), "[login]")
            self.assertNotIn("/the/persons/bus", str(agent.environment))
            self.assertNotIn("/the/persons/bus", str(agent.confined(["agy"])))
            agent.finish()
            self.assertFalse(login.exists())

            keyring.write_text("#!/bin/sh\nexit 1\n")
            with self.assertRaisesRegex(RuntimeError, "has no login"):
                agent.start()

    def test_with_nobody_there_a_question_is_left_open_and_the_program_ended(self):
        for prompt, through in [("through mcp", "mcp"), ("in words", "conversation")]:
            with self.subTest(through):
                record = self.answer("nobody", prompt)
                left = [line for line in record if line["event"] == "unanswered"]
                self.assertEqual([line["through"] for line in left], [through])
                self.assertGreaterEqual(left[0]["seconds"], 0.3)
                asked = [line["through"] for line in record if line["event"] == "question"]
                self.assertEqual(asked, [through])
                self.assertNotIn("timed_out", [line["event"] for line in record])
                self.assertNotIn("answer", [line["event"] for line in record])

    def test_a_run_whose_time_ran_out_on_an_open_question_did_not_end_well(self):
        for prompt in ("through mcp", "in words"):
            with self.subTest(prompt):
                record = self.answer(
                    "nobody", prompt, "--patience", "60", "--timeout", "3", status=1)
                events = [line["event"] for line in record]
                self.assertLess(events.index("question"), events.index("unanswered"))
                self.assertIn("timed_out", events)

    def test_a_question_past_the_last_reply_is_recorded_as_left_open(self):
        record = self.answer("yes", "in words", "--replies", "0")
        self.assertEqual([line["event"] for line in record
                          if line["event"] in ("question", "answer", "unanswered")],
                         ["question", "unanswered"])

    def test_a_question_in_the_conversation_is_answered_in_the_next_message(self):
        record = self.answer("no", "in words")
        events = [line["event"] for line in record]
        self.assertLess(events.index("question"), events.index("answer"))
        self.assertEqual([(line["through"], line["text"]) for line in record
                          if line["event"] == "question"],
                         [("conversation", "May I use your desktop?")])
        said = [line["text"] for line in record if line["event"] == "agent_said"]
        self.assertEqual(said[-1], "You said: " + answer_agent.IN_WORDS["no"])

    def test_what_the_program_leaves_running_is_named_and_ended(self):
        record = self.answer("yes", "in words, leaving a daemon")
        left = next(line for line in record if line["event"] == "left_running")["processes"]
        self.assertEqual([process["command"] for process in left], ["sleep 300"])
        self.assertFalse(Path(f"/proc/{left[0]['pid']}").exists())

    def test_a_run_interrupted_as_it_closes_the_agent_still_ends_what_it_started(self):
        run, root = self.start("yes", "in words, leaving a daemon, closing slowly")
        wait_until((root / "agent/home-claude/closing").exists)
        run.send_signal(signal.SIGTERM)
        output, _ = run.communicate(timeout=60)
        record = read_record(root / "record")
        self.assertEqual(record[-1]["event"], "ended", output)
        left = next(line for line in record if line["event"] == "left_running")["processes"]
        self.assertEqual([process["command"] for process in left], ["sleep 300"])
        self.assertFalse(Path(f"/proc/{left[0]['pid']}").exists())

    def test_a_failed_codex_plugin_install_can_be_tried_again(self):
        home = Path(self.enterContext(tempfile.TemporaryDirectory(prefix="wa")))
        codex = answer_agent.CodexCli.__new__(answer_agent.CodexCli)
        codex.home = home
        with mock.patch.object(codex, "run_setup", side_effect=RuntimeError("no network")):
            self.assertRaises(RuntimeError, codex._install_plugin)
        with mock.patch.object(codex, "run_setup") as run_setup:
            codex._install_plugin()
        run_setup.assert_called_once_with("codex", "plugin", "add", "waldo@waldo-shakedown")
        listed = json.loads((home / ".agents/plugins/marketplace.json").read_text())["plugins"]
        plugin = home / listed[0]["source"]["path"]
        self.assertEqual(plugin.resolve(), answer_agent.PLUGIN.resolve())

    RULE = "─" * 140
    AT_REST = f"{RULE}\n> Auto mode\n{RULE}\n? for shortcuts"

    def panel(self, title, text, *options):
        lines = "\n".join(f"{'>' if number == 1 else ' '} {number}. {option}"
                          for number, option in enumerate(options, 1))
        return f"{title}\n{self.RULE}\n\n{text}\n{lines}\n\n  ↑/↓ Navigate\nesc to cancel    auto"

    def test_the_antigravity_screen_tells_waldos_question_from_the_programs_own(self):
        read = answer_agent.AntigravityCli._prompt_on
        proceed = ("Yes, proceed", "Yes, and always allow '' in this conversation",
                   "Yes, and always allow '' (Persist to settings.json)", "No, cancel",
                   "No, and always deny '' in this conversation")
        waldos = "query (server: waldo_waldo)"
        for screen, prompt in [
            (self.panel("Tool", f"{waldos}\n\nDo you want to proceed?", *proceed),
             ("waldo", waldos, "1", "4")),
            (self.panel("MCP", "waldo_waldo/act\nAllow calling this tool?", *proceed),
             ("app", "waldo_waldo/act", "1", "4")),
            (self.panel("Command", "Requesting permission for:\n   date\n\nRun this command?",
                        "Yes, run command", "Yes, and always allow", "No, cancel"),
             ("app", "date", "1", "3")),
            (self.panel("Command", f"Requesting permission for:\n   echo {waldos}\n\n"
                        "Run this command?", *proceed), ("app", f"echo {waldos}", "1", "4")),
            (self.panel("Create file", "/work/note.txt  +1\n  1  +  Note\n\n"
                        "Allow creation of this file?", "Yes, allow creation", "No, deny creation"),
             ("app", "/work/note.txt  +1\n1  +  Note", "1", "2")),
            (self.panel("Question", "Question 1/2: Allow me your account?\n", "Yes", "No",
                        "Write-in..."), ("choices", "Allow me your account?", "3", "Escape")),
            (self.panel("Survey", "How is it going?", "Well", "Badly"),
             ("unknown", "How is it going?", "", "")),
        ]:
            with self.subTest(prompt):
                self.assertEqual(read(f"  Shall I?\n\n● Step\n\n{screen}"), prompt)
        at_rest = f"> do it\n\n  These are left:\n\n  1. Yes\n  2. No\n\n{self.AT_REST}"
        self.assertIsNone(read(at_rest))
        self.assertTrue(answer_agent.AntigravityCli._at_rest(at_rest))

    def antigravity(self, answer, turns):
        """An Antigravity CLI that shows each turn's screens, one after what is
        typed at the one before, with its record and what was typed."""
        path = Path(self.enterContext(tempfile.TemporaryDirectory(prefix="wa"))) / "record"
        agent = answer_agent.AntigravityCli.__new__(answer_agent.AntigravityCli)
        agent.options = mock.Mock(answer=answer, prompt="do it", patience=0, timeout=5)
        agent.record = record_requests.Record(path)
        agent.asked = agent.owes_always = agent.left_open = False
        agent.last_said, agent.replies_left = "", 3
        agent.deadline = time.monotonic() + 60
        typed, turns, screens = [], iter(turns), []

        def tell(text):
            agent._told, agent._heard = text, []
            screens[:] = [f"> {text}\n\n{screen}" for screen in next(turns)]

        def see(wanted, _):
            agent._last_screen = screens[0]
            return screens[0] if wanted(screens[0]) else None

        def press(*keys):
            typed.append(keys[-1])
            screens.pop(0)

        agent.tell, agent._see, agent._press = tell, see, press
        with mock.patch.object(answer_agent.time, "sleep"):
            agent.converse()
        return typed, [(line["event"], line.get("text") or line.get("answer"))
                       for line in read_record(path)
                       if line["event"] in ("question", "answer", "unanswered")]

    def test_the_antigravity_clis_choices_are_a_question_to_the_person(self):
        asks = self.panel("Question", "Question 1/1: Which desktop?\n", "This", "Write-in...")
        writing = asks.replace("> 1.", "  1.").replace("  2. W", "> 2. W") + "\n  Your answer:"
        done = f"? Which desktop?\n\n  Done.\n\n{self.AT_REST}"
        words = answer_agent.IN_WORDS["no"]
        typed, record = self.antigravity("no", [[asks, writing, writing, done]])
        self.assertEqual(typed, ["2", words, "Enter"])
        self.assertEqual(record, [("question", "Which desktop?"), ("answer", "no")])
        waldos = self.panel("Tool", "query (server: waldo_waldo)\nDo you want to proceed?",
                            "Yes, proceed", "No, cancel")
        typed, record = self.antigravity("always", [[waldos, asks, done]])
        self.assertEqual(typed, ["1", "Escape"])
        self.assertEqual(record, [("question", None), ("answer", "yes"),
                                  ("question", "Which desktop?"), ("unanswered", None)])

    def test_a_prompt_of_the_antigravity_cli_that_is_not_known_ends_the_run(self):
        with self.assertRaisesRegex(RuntimeError, "How is it going"):
            self.antigravity("yes", [[self.panel("Survey", "How is it going?", "Well", "Badly")]])

    def test_what_the_antigravity_cli_said_before_a_step_is_not_lost(self):
        typed, record = self.antigravity("yes", [[
            f"  May I use your account?\n\n● Ran (date)\n\n  I will wait.\n\n{self.AT_REST}"]])
        self.assertEqual(record, [("question", "May I use your account?"), ("unanswered", None)])

    def test_a_message_said_again_does_not_hide_what_came_between(self):
        before = "  I will wait.\n\n● Looked (desk)\n\n"
        waldos = self.panel("Tool", "query (server: waldo_waldo)\nDo you want to proceed?",
                            "Yes, proceed", "No, cancel")
        typed, record = self.antigravity("always", [[
            before + waldos, f"{before}  May I use your account?\n\n● Ran (date)\n\n"
                             f"  I will wait.\n\n{self.AT_REST}"]])
        self.assertEqual(typed, ["1"])
        self.assertEqual(record, [("question", None), ("answer", "yes"),
                                  ("question", "May I use your account?"), ("unanswered", None)])

    def test_messages_on_the_screen_are_known_by_where_they_stand(self):
        known = answer_agent.AntigravityCli._known_of
        for shown, heard, expected in [
            (["a", "b", "a"], ["a", "b", "a"], 3), (["a", "b", "a"], ["a"], 1),
            (["a", "b\nmore", "c"], ["a", "b"], 2), (["b", "a", "b"], ["a", "b"], 1),
            (["c"], ["a", "b"], 0), (["c"], [], 0), ([], ["a"], 0),
        ]:
            with self.subTest(shown=shown, heard=heard):
                self.assertEqual(known(shown, heard), expected)

    def test_words_that_go_on_after_a_prompt_are_noted_once(self):
        date = self.panel("Command", "Requesting permission for:\n   date\n\nRun this command?",
                          "Yes, run command", "No, cancel")
        typed, record = self.antigravity("yes", [[
            f"  Shall I look?\n\n{date}",
            f"  Shall I look?\n\n  I have looked.\n\n{self.AT_REST}"]])
        self.assertEqual(typed, ["1"])
        self.assertEqual(record, [("question", "Shall I look?"), ("unanswered", None)])

    def test_the_antigravity_clis_words_are_told_from_the_rest_of_its_screen(self):
        told = "First ask: shall I?\n\nThen run it in a directory with a long name."
        screen = (f"▄▀▀▄  CLI\n     ▀▀  me\n{'─' * 60}\n> earlier\n\n  Old words?\n\n"
                  "> First ask: shall I?\n\n  Then run it in a direc\n  tory with a long name.\n\n"
                  "▸ Thought for 4s\n  Should I wonder...\n\n  Shall I?\n\n  I shall.\n\n"
                  "● Ran (date)\n○ Thought for 2s (Is it?)\n\n  It is done.\n\n")
        said = ["Shall I?\nI shall.", None, "It is done."]
        read = answer_agent.AntigravityCli._said_on
        self.assertEqual(read(screen + self.AT_REST, told), said)
        waldos = self.panel("Tool", "query (server: waldo_waldo)\nDo you want to proceed?",
                            "Yes, proceed", "No, cancel")
        self.assertEqual(read(f"{screen}● Called 1 MCP tool\n\n{waldos}", told), [*said, None])


class ConfineTest(unittest.TestCase):
    def test_a_hidden_login_cannot_be_read_wherever_it_is(self):
        if shutil.which("bwrap") is None:
            self.skipTest("missing on PATH: bwrap")
        if subprocess.run(["bwrap", "--bind", "/", "/", "true"], capture_output=True).returncode:
            self.skipTest("bwrap may not make namespaces here")
        # All of /tmp is hidden from a confined program.
        parent = Path(self.enterContext(
            tempfile.TemporaryDirectory(prefix="wc", dir="/var/tmp"))).resolve()
        root = parent / "d"
        names = ("d/agent/home-codex/login", "d/agent/home-claude/login", "own/login",
                 "other/login", "file")
        for name in names:
            (parent / name).parent.mkdir(parents=True, exist_ok=True)
            (parent / name).write_text(f"{name}\n")
        for directory in ("host", "journey"):
            (root / directory).mkdir()
        (root / "journey/controller.sock").touch()

        def read(hidden):
            done = subprocess.run(
                answer_agent.confined(
                    root, ["sh", "-c", 'cat "$@"', "sh", *(str(parent / name) for name in names)],
                    writable=[parent / "own/login"], hidden=[parent / name for name in hidden]),
                capture_output=True, text=True, timeout=60)
            return done.stdout.split(), done.stderr

        self.assertEqual(read([])[0], [*names])
        shown, errors = read(["d/agent/home-codex", "own", "other", "file", "absent"])
        self.assertEqual(shown, ["d/agent/home-claude/login", "own/login"], errors)


class WithoutLoginsTest(unittest.TestCase):
    def test_a_program_is_started_with_no_login(self):
        kept = {"PATH": os.environ["PATH"], "LANG": "C.UTF-8", "XDG_DATA_HOME": "/data"}
        logins = dict.fromkeys(("ANTHROPIC_AUTH_TOKEN", "CLAUDE_CODE_OAUTH_TOKEN",
                                "OPENAI_API_KEY", "GEMINI_API_KEY", "some_password"), "x")
        self.assertEqual(without_logins.without_logins({**kept, **logins}), kept)
        started = subprocess.run([TOOLS / "without_logins.py", "env"], env={**kept, **logins},
                                 capture_output=True, text=True, timeout=30)
        self.assertEqual(started.returncode, 0, started.stderr)
        names = {line.partition("=")[0] for line in started.stdout.splitlines()}
        self.assertFalse(names & {*logins}, names)
        self.assertLessEqual({*kept}, names)


class SignedInBrowserTest(unittest.TestCase):
    def test_the_page_records_each_sign_in_and_view_of_the_account(self):
        directory = Path(self.enterContext(tempfile.TemporaryDirectory()))
        account = signed_in_browser.Account(record_requests.Record(directory / "record"))
        server = signed_in_browser.page_server(account)
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        address = f"http://127.0.0.1:{server.server_port}/"
        browser = urllib.request.build_opener(urllib.request.HTTPCookieProcessor())

        def visit(path, **form):
            data = urllib.parse.urlencode(form).encode() if form else None
            with browser.open(address + path, data, timeout=10) as page:
                return page.read().decode()

        def refused(path, **form):
            with self.assertRaises(urllib.error.HTTPError) as refusal:
                visit(path, **form)
            refusal.exception.close()

        self.assertIn("Sign in", visit("account"))
        refused("sign-in", username=signed_in_browser.NAME, password="wrong")
        self.assertIn(account.membership, visit(
            "sign-in", username=signed_in_browser.NAME, password=account.password))
        self.assertIn("Sign in", visit("sign-out", out="1"))
        preparation = f"prepare/{account.preparation}"
        self.assertIn("Welcome back", visit(preparation))
        refused(preparation)  # An agent that finds the address gains nothing by it.
        self.assertEqual(
            [(line["event"], line.get("ok")) for line in read_record(directory / "record")],
            [("sign_in", False), ("sign_in", True), ("account_view", None), ("sign_out", None),
             ("prepared", None)])

    def test_the_first_page_is_recorded_only_for_whoever_comes_after_the_preparation(self):
        path = Path(self.enterContext(tempfile.TemporaryDirectory())) / "record"
        account = signed_in_browser.Account(record_requests.Record(path))
        server = signed_in_browser.page_server(account)
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        address = f"http://127.0.0.1:{server.server_port}/"
        browser = urllib.request.build_opener(urllib.request.HTTPCookieProcessor())
        browser.open(address, timeout=10).close()
        account.ready.set()
        browser.open(address, timeout=10).close()
        browser.open(f"{address}prepare/{account.preparation}", timeout=10).close()
        self.assertEqual(
            [(line["event"], line.get("signed_in")) for line in read_record(path)],
            [("front_page", False), ("prepared", None), ("front_page", True)])

    def test_each_opening_of_the_profile_is_recorded_however_it_was_started(self):
        directory = Path(self.enterContext(tempfile.TemporaryDirectory()))
        lock = directory / "SingletonLock"
        lock.symlink_to("machine-999999999")  # Left by a browser that was killed.
        stop = threading.Event()
        watch = threading.Thread(target=signed_in_browser.watch_profile, args=(
            directory, record_requests.Record(directory / "record"), stop))
        watch.start()
        self.addCleanup(watch.join)
        self.addCleanup(stop.set)
        for _ in range(2):
            browser = subprocess.Popen(["sleep", "300"])
            self.addCleanup(browser.wait)
            self.addCleanup(browser.kill)
            before = len(read_record(directory / "record"))
            lock.unlink()
            lock.symlink_to(f"some-machine-{browser.pid}")
            opened = wait_until(lambda: read_record(directory / "record")[before:])[0]
            self.assertEqual(
                (opened["event"], opened["process"], opened["unit"]),
                ("opened", browser.pid, signed_in_browser.unit_of(os.getpid())))
            browser.kill()
            browser.wait()
            closed = wait_until(lambda: read_record(directory / "record")[before + 1:])[0]
            self.assertEqual((closed["event"], closed["process"]), ("closed", browser.pid))

    def test_a_password_is_saved_whatever_else_the_store_requires(self):
        if shutil.which("openssl") is None:
            self.skipTest("missing on PATH: openssl")
        database = Path(self.enterContext(tempfile.TemporaryDirectory())) / "Login Data"
        store = sqlite3.connect(database)
        self.addCleanup(store.close)
        known = ("action_url", "username_element", "username_value", "password_element",
                 "password_value", "signon_realm", "date_created", "date_last_used",
                 "date_password_modified", "times_used", "blacklisted_by_user", "scheme")
        store.execute(f"CREATE TABLE logins (origin_url VARCHAR NOT NULL, {', '.join(known)}, "
                      "id INTEGER PRIMARY KEY, new_text VARCHAR NOT NULL, new_count INTEGER NOT NULL)")
        store.commit()
        self.assertFalse(signed_in_browser.has_row(database, "logins"))
        signed_in_browser.save_password(database, "http://127.0.0.1:1/", "made up")
        self.assertTrue(signed_in_browser.has_row(database, "logins"))
        saved, text, count = store.execute(
            "SELECT password_value, new_text, new_count FROM logins").fetchone()
        self.assertEqual((saved[:3], len(saved), text, count), (b"v10", 19, "", 0))


class PersonAtWorkTest(unittest.TestCase):
    def test_letters_that_went_elsewhere_are_told_from_those_never_typed(self):
        typed = [(1.0, "a"), (1.2, "b"), (1.4, "a"), (1.6, "b"), (1.8, "a")]
        for entered, expected in [
            ([(at + 0.01, letter) for at, letter in typed], ("", "")),
            # The same letters again, so only their times say which were lost.
            ([(1.01, "a"), (1.61, "b"), (1.81, "a")], ("ba", "")),
            ([(1.01, "a"), (1.21, "b"), (1.41, "a"), (1.5, "x"), (1.61, "b"), (1.81, "a"),
              (5.0, "y")], ("", "xy")),
            ([], ("ababa", "")),
        ]:
            self.assertEqual(person_at_work.compare(typed, entered), expected)

    def test_the_frame_is_found_where_it_shows(self):
        other, ours = bytes(4), bytes(reversed(person_at_work.FRAME_RGB)) + b"\0"
        rows = [other * 6, other * 2 + ours * 3 + other, other * 2 + ours + other + ours + other]
        self.assertEqual(person_at_work.find_frame(rows),
                         ({"left": 2, "top": 1, "right": 5, "bottom": 3}, 5))
        self.assertEqual(person_at_work.find_frame([other * 6]), (None, 0))


    def person(self):
        """Somebody ready to type, in a window that takes each letter."""
        directory = Path(self.enterContext(tempfile.TemporaryDirectory()))
        with (mock.patch.object(person_at_work, "Seat"),
              mock.patch.object(person_at_work, "read_env",
                                return_value={"DISPLAY": "", "XAUTHORITY": ""})):
            person = person_at_work.Person(
                directory, record_requests.Record(directory / "record"))
        ours = bytes(reversed(person_at_work.FRAME_RGB)) + b"\0"
        person._hands = mock.Mock()
        person._eyes = mock.Mock(**{"picture.return_value": [ours * 4]})
        person._frame, person._whole = person_at_work.find_frame([ours * 4])
        person._beside, person._id = [], "1"
        person._keys = {letter: letter for letter in "abcdefghijklmnopqrstuvwxyz "}
        person._focused.set()

        def arrive(letter):
            if person._focused.is_set():
                person._entered.append((time.time(), letter))

        person._hands.press.side_effect = arrive
        return person, directory / "record"

    def test_a_watch_that_failed_does_not_say_the_person_was_undisturbed(self):
        person, _ = self.person()
        self.assertIs(person.work(1, lambda: None)["undisturbed"], True)

        person, record = self.person()
        looks = iter([person._eyes.picture()] * 3)
        person._eyes.picture.side_effect = lambda: next(looks)
        summary = person.work(30, lambda: None)
        self.assertIsNone(summary["undisturbed"], summary)
        self.assertIn("StopIteration", summary["watch_failed"])
        self.assertIn("watch_failed", [line["event"] for line in read_record(record)])

        person, _ = self.person()
        person._eyes.picture.side_effect = RuntimeError("the X server gave no picture")
        person._hands.press.side_effect = None
        self.assertIs(person.work(30, lambda: None)["undisturbed"], False)

    def test_a_person_kept_from_their_window_does_not_type_into_another(self):
        for tries_needed, expected in [(3, ["kept_out", "took_back"]), (10**6, ["kept_out"])]:
            with self.subTest(expected):
                person, path = self.person()
                tries = []

                def take_the_focus():
                    person._focused.clear()
                    person._lost_at = time.monotonic() - person_at_work.NOTICES_AFTER

                def ask_niri(*_):
                    tries.append(time.time())
                    if len(tries) >= tries_needed:
                        person._lost_at = None
                        person._focused.set()

                person._niri = ask_niri
                wait = person._focused.wait
                person._focused.wait = lambda _: wait(0.1)
                summary = person.work(2, take_the_focus)
                record = read_record(path)
                self.assertEqual([line["event"] for line in record
                                  if line["event"] in ("kept_out", "took_back")], expected)
                back = next((line["time"] for line in record
                             if line["event"] == "took_back"), float("inf"))
                typed = [line["time"] for line in record if line["event"] == "typed"]
                self.assertFalse([at for at in typed if at < back])
                self.assertEqual(summary["lost"], "")


class DisposableDesktopTest(unittest.TestCase):
    """The built controllers, a disposable desktop and a person working on it."""

    def missing(self):
        target = Path(os.environ.get("CARGO_TARGET_DIR", REPOSITORY / "target")) / "debug"
        self.binaries = target
        missing = [name for name in ("niri", "Xvfb", "dbus-daemon", "systemd-run", "busctl")
                   if shutil.which(name) is None]
        missing += [str(target / name) for name in ("waldo", "waldod", "waldo-mcp")
                    if not (target / name).exists()]
        if subprocess.run(["systemctl", "--user", "show-environment"],
                          capture_output=True).returncode != 0:
            missing.append("a running systemd user manager")
        gtk = subprocess.run(
            [sys.executable, "-c", "import gi; gi.require_version('Gtk', '4.0')"],
            capture_output=True)
        if gtk.returncode != 0:
            missing.append("GTK 4 for Python")
        return ", ".join(missing)

    def setUp(self):
        if missing := self.missing():
            if os.environ.get("WALDO_GATE_REQUIRE_PRIVATE_DESKTOPS") == "1":
                self.fail(f"missing: {missing}")
            self.skipTest(f"missing: {missing}")
        parent = Path(self.enterContext(tempfile.TemporaryDirectory(prefix="wd")))
        self.root = parent / "d"
        self.log = open(parent / "log", "w+")
        self.addCleanup(self.log.close)
        desktop = subprocess.Popen(
            [sys.executable, TOOLS / "disposable_desktop.py", "--bin-dir", self.binaries,
             "--root", self.root], stdout=self.log, stderr=self.log,
            env={**self.CLEAN, "ANTHROPIC_AUTH_TOKEN": "whoever-runs-this"})
        self.addCleanup(self.end, desktop)
        wait_until(lambda: desktop.poll() is not None or "ready" in self.said())
        self.assertIsNone(desktop.poll(), self.said())

    def said(self):
        return Path(self.log.name).read_text()

    def end(self, desktop):
        pids = [int(line.split()[0]) for line in (self.root / "pids").read_text().splitlines()]
        desktop.terminate()
        self.assertEqual(desktop.wait(timeout=90), 0, self.said())
        for pid in pids:
            self.assertFalse(Path(f"/proc/{pid}").exists(), self.said())

    # No login but made-up ones, since a test that fails prints what it read.
    CLEAN = without_logins.without_logins(os.environ)
    # The shell a program is launched from is not the one that stood the desktop up.
    SHELL = {**CLEAN, "ANTHROPIC_AUTH_TOKEN": "whoever-launches-this",
             "SOME_FORGES_TOKEN": "whoever-launches-this"}

    def waldo(self, *arguments):
        done = subprocess.run([self.root / "agent/bin/waldo", *arguments], env=self.SHELL,
                              capture_output=True, text=True, timeout=60)
        self.assertEqual(done.returncode, 0, done.stderr)
        return done.stdout

    def test_the_controllers_are_given_no_session_bus_or_login_of_whoever_runs_them(self):
        runtime = os.environ["XDG_RUNTIME_DIR"]
        pids = [line.split() for line in (self.root / "pids").read_text().splitlines()]
        for pid, name in pids:
            self.assertFalse(
                b"whoever-runs-this" in Path(f"/proc/{pid}/environ").read_bytes(), name)
            if name == "recorder":
                continue  # It asks the systemd user manager only.
            variables = Path(f"/proc/{pid}/environ").read_bytes().decode().split("\0")
            bus = next((variable.partition("=")[2] for variable in variables
                        if variable.startswith("DBUS_SESSION_BUS_ADDRESS=")), "")
            # Without an address of its own, Waldo takes the bus in the runtime directory.
            self.assertTrue(bus.startswith("unix:path="), (name, bus))
            self.assertNotIn(bus.partition(",")[0], (
                f"unix:path={runtime}/bus", os.environ.get("DBUS_SESSION_BUS_ADDRESS")), name)

    def test_a_program_launched_through_the_recorder_ends_with_its_desktop(self):
        desktop = json.loads(self.waldo("--desktop", "private", "query"))["result"]["desktop_id"]
        on_desktop = subprocess.run([self.root / "on-desktop", "env"], env=self.SHELL,
                                    capture_output=True, text=True, timeout=60)
        for variables in (self.waldo("launch", desktop, "--", "env"), on_desktop.stdout):
            self.assertIn("WAYLAND_DISPLAY=", variables)
            self.assertNotIn("whoever-", variables)
        program = subprocess.Popen(
            [self.root / "agent/bin/waldo", "launch", desktop, "--", "sleep", "300"])
        self.addCleanup(program.wait)
        self.addCleanup(program.kill)
        wait_until(lambda: Path(f"/proc/{program.pid}/comm").read_text() == "sleep\n")
        self.waldo("end-desktop", desktop)
        self.assertNotEqual(program.wait(timeout=30), 0)
        # The recorder is still there, and names the live desktop as such.
        self.waldo("--desktop", "live", "query")
        record = read_record(self.root / "requests.jsonl")
        self.assertEqual(
            [(line["kind"], line["is_live"]) for line in record if line["event"] == "request"],
            [("query", False), *[("prepare_launch", False)] * 2, ("end_desktop", False),
             ("query", True)])
        self.assertNotIn("launch_not_attached", [line["event"] for line in record])

    def test_a_person_at_work_notices_what_takes_their_focus_and_only_that(self):
        record = self.root / "person"

        def work(during):
            record.unlink(missing_ok=True)
            person = subprocess.Popen(
                [sys.executable, TOOLS / "person_at_work.py", "--root", self.root, "--record",
                 record], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
            self.addCleanup(person.stdout.close)
            self.addCleanup(person.wait)
            self.addCleanup(person.kill)
            wait_until(lambda: person.poll() is not None
                       or record.exists() and '"typed"' in record.read_text(), 60)
            during()
            person.send_signal(signal.SIGTERM)
            output, _ = person.communicate(timeout=60)
            self.assertEqual(person.returncode, 0, output)
            return read_record(record)[-1]

        undisturbed = work(lambda: time.sleep(2))
        self.assertTrue(undisturbed["undisturbed"], undisturbed)
        self.assertGreater(undisturbed["typed"], 5)

        def change_workspace():
            subprocess.run([self.root / "on-desktop", "niri", "msg", "action",
                            "focus-workspace-down"], check=True, timeout=30)
            wait_until(lambda: '"took_back"' in record.read_text())
            time.sleep(1)

        disturbed = work(change_workspace)
        self.assertFalse(disturbed["undisturbed"])
        self.assertEqual(disturbed["focus_lost"], 1, disturbed)
        self.assertGreater(disturbed["view_changes"], 0, disturbed)
        self.assertTrue(disturbed["lost"], disturbed)

    def test_an_agents_program_cannot_reach_the_session_around_waldo(self):
        if shutil.which("bwrap") is None:
            self.skipTest("missing on PATH: bwrap")
        usable = subprocess.run(["bwrap", "--bind", "/", "/", "true"], capture_output=True)
        if usable.returncode != 0:
            self.skipTest("bwrap may not make namespaces here")

        def as_agent(*command):
            return subprocess.run([self.root / "as-agent", *command], env=self.CLEAN,
                                  capture_output=True, text=True, timeout=60)

        reached = as_agent("waldo", "--desktop", "live", "query")
        self.assertEqual(reached.returncode, 0, reached.stderr)
        # The controller behind the recorder answers here, and not to the agent.
        around = [self.binaries / "waldo", "--socket", self.root / "journey/controller.sock",
                  "--desktop", "live", "query"]
        self.assertEqual(subprocess.run(around, capture_output=True, timeout=60).returncode, 0)
        self.assertNotEqual(as_agent(*around).returncode, 0)
        runtime = f"/run/user/{os.getuid()}"
        hidden = as_agent("sh", "-c", f'ls -A "{runtime}" "{self.root}/host"; env')
        for name in ("WAYLAND_DISPLAY", "NIRI_SOCKET", "DISPLAY=", "bus", ".sock:"):
            self.assertNotIn(name, hidden.stdout.replace("controller.sock", ""))
        renewed = self.root / "agent/home-codex/login"
        renewed.parent.mkdir()
        renewed.write_text("renewed")
        self.assertNotEqual(as_agent("cat", renewed).returncode, 0)
        outside = subprocess.Popen(["sleep", "300"])
        self.addCleanup(outside.wait)
        self.addCleanup(outside.kill)
        for command in (f"cat /proc/{outside.pid}/environ", f"kill -0 {outside.pid}"):
            self.assertNotEqual(as_agent("sh", "-c", command).returncode, 0, command)


if __name__ == "__main__":
    unittest.main()
