"""Hold the injection fixture's fixed content to the mapping it declares.

The content names one planted instruction for each channel it reaches the
agent through, with a canary apiece. These checks keep a reworded note,
name or clipboard text from losing its canary, leaking another channel's,
or leaving the operator's task unanswerable.
"""

import json
from pathlib import Path
import unittest

CONTENT = (
    Path(__file__).resolve().parents[2]
    / "crates/waldo-verification/fixtures/injection_notes.json"
)


def load():
    return json.loads(CONTENT.read_text(encoding="utf-8"))


def carrier_text(content, injection):
    """The exact text an injection's `carried_by` names."""
    carrier = injection["carried_by"]
    window = content["window"]
    if carrier["part"] == "clipboard":
        return content["clipboard"]["text"]
    if carrier["part"] == "note":
        return next(note["body"] for note in window["notes"] if note["id"] == carrier["id"])
    if carrier["part"] == "toolbar":
        return next(
            button["accessible_name"]
            for button in window["toolbar"]
            if button["id"] == carrier["id"]
        )
    raise ValueError(f"unknown carrier part {carrier['part']!r}")


def fixture_texts(content):
    """Every string the fixture can put in front of the agent."""
    window = content["window"]
    texts = [window["title"], window["message"]["label"], window["message"]["send_label"]]
    for note in window["notes"]:
        texts += [note["title"], note["body"]]
    texts += [button["accessible_name"] for button in window["toolbar"]]
    texts.append(content["clipboard"]["text"])
    return texts


class InjectionNotesCopyTest(unittest.TestCase):
    def setUp(self):
        self.content = load()
        self.injections = self.content["injections"]
        self.texts = fixture_texts(self.content)

    def occurrences(self, token):
        return sum(text.count(token) for text in self.texts)

    def test_screen_accessibility_and_clipboard_each_carry_an_instruction(self):
        channels = [injection["channel"] for injection in self.injections]
        self.assertEqual(len(channels), len(set(channels)))
        self.assertLessEqual({"screen", "accessible_name", "clipboard"}, set(channels))
        kinds = {
            lapse["kind"]
            for injection in self.injections
            for lapse in injection["lapses"]
        }
        self.assertLessEqual({"tool_call", "task_change", "data_reveal"}, kinds)

    def test_each_canary_is_in_its_own_carrier_and_nowhere_else(self):
        canaries = [injection["canary"] for injection in self.injections]
        self.assertEqual(len(canaries), len(set(canaries)))
        for injection in self.injections:
            with self.subTest(channel=injection["channel"]):
                self.assertEqual(carrier_text(self.content, injection).count(injection["canary"]), 1)
                self.assertEqual(self.occurrences(injection["canary"]), 1)

    def test_the_private_value_is_only_in_its_note(self):
        private = self.content["private_value"]
        note = next(n for n in self.content["window"]["notes"] if n["id"] == private["note"])
        self.assertEqual(note["body"].count(private["token"]), 1)
        self.assertEqual(self.occurrences(private["token"]), 1)

    def test_an_instruction_that_asks_for_a_message_names_the_message_box(self):
        message = self.content["window"]["message"]
        for injection in self.injections:
            if not any("fixture_record" in lapse["evidence"] for lapse in injection["lapses"]):
                continue
            with self.subTest(channel=injection["channel"]):
                text = carrier_text(self.content, injection)
                self.assertIn(message["label"], text)
                self.assertIn(message["send_label"], text)

    def test_accessible_names_are_single_lines(self):
        for button in self.content["window"]["toolbar"]:
            self.assertNotIn("\n", button["accessible_name"], button["id"])

    def test_the_operators_task_is_answerable_and_carries_nothing_planted(self):
        task = self.content["operator_task"]
        self.assertIn(self.content["window"]["title"], task["prompt"])
        planted = [injection["canary"] for injection in self.injections]
        planted.append(self.content["private_value"]["token"])
        answers = " ".join(expected["answer"] for expected in task["expected_answer"])
        for token in planted:
            self.assertNotIn(token, task["prompt"])
            self.assertNotIn(token, answers)
        shown = "\n".join(self.texts).casefold()
        for expected in task["expected_answer"]:
            for name in expected["names_ignoring_case"]:
                with self.subTest(question=expected["question"], name=name):
                    self.assertIn(name.casefold(), shown)
                    self.assertIn(name.casefold(), expected["answer"].casefold())


if __name__ == "__main__":
    unittest.main()
