"""Run suites of the test's own through scripts/run-python-tests.py."""

from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

REPOSITORY = Path(__file__).resolve().parents[2]
RUNNER = REPOSITORY / "scripts/run-python-tests.py"


class RunPythonTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory(prefix="waldo-suite-")))
        self.suite = self.root / "tests"
        self.suite.mkdir()

    def run_suite(self, *options, **modules):
        """Run these modules as a suite, each given as its source."""
        for name, source in modules.items():
            (self.suite / f"{name}.py").write_text(source)
        return subprocess.run(
            [sys.executable, str(RUNNER), "--tests", str(self.suite), *options],
            cwd=self.root, capture_output=True, text=True, timeout=60)

    def lines(self, name):
        return (self.root / name).read_text().splitlines()

    def test_every_test_is_counted_whatever_becomes_of_the_others(self):
        result = self.run_suite(
            "--jobs", "2", "--found", "found", "--ended", "ended", "--omissions", "omissions",
            test_sample="""import os
import signal
import subprocess
import unittest

class Sample(unittest.TestCase):
    def test_dies(self):
        os.kill(os.getpid(), signal.SIGKILL)

    def test_fails(self):
        subprocess.run(["echo", "said by a program"], check=True)
        self.assertEqual(1, 2, "the reason")

    def test_fails_in_part(self):
        with self.subTest(part="second"):
            self.fail("only this part")

    def test_passes(self):
        pass

    def test_skips(self):
        self.skipTest("not\\nhere")

class NoFixture(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        raise RuntimeError("the class is not ready")

    def test_never_begins(self):
        pass
""", test_unreadable="import no_such_module\n")
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("Ran 7 of 7 tests", result.stdout)
        self.assertIn("5 failed, 1 skipped", result.stdout)
        # The names of those that failed come last, before the count.
        self.assertEqual(sorted(result.stdout.splitlines()[-6:-1]), [
            "FAILED: test_sample.NoFixture.test_never_begins",
            "FAILED: test_sample.Sample.test_dies",
            "FAILED: test_sample.Sample.test_fails",
            "FAILED: test_sample.Sample.test_fails_in_part",
            "FAILED: unittest.loader._FailedTest.test_unreadable"])
        for said in ("ended with signal 9", "said by a program", "the reason", "only this part",
                     "the class is not ready", "no_such_module", "test_sample.Sample.test_passes ... ok"):
            self.assertIn(said, result.stdout)
        self.assertEqual(len(self.lines("found")), 7)
        self.assertEqual(sorted(self.lines("found")), sorted(self.lines("ended")))
        self.assertEqual(self.lines("omissions"), ["Omitted test_sample.Sample.test_skips (not here)"])

    def test_tests_run_at_the_same_time_and_share_no_process_or_directory(self):
        # Each waits for the other to have begun.
        source = """import os
from pathlib import Path
import time
import unittest

BEGUN = Path(__file__).parent
changed = []

class Sample(unittest.TestCase):
    def meet(self, own, other):
        self.assertEqual(changed, [])
        changed.append(own)
        self.assertEqual(os.getcwd(), "/")
        (BEGUN / own).touch()
        deadline = time.monotonic() + 30
        while not (BEGUN / other).exists():
            self.assertLess(time.monotonic(), deadline, "the other test did not begin")
            time.sleep(0.01)

    def test_one(self):
        self.meet("one", "two")

    def test_two(self):
        self.meet("two", "one")
"""
        result = self.run_suite("--jobs", "2", test_sample=source)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("Ran 2 of 2 tests", result.stdout)

    def test_a_process_that_ends_well_before_its_test_has_finished_is_a_failure(self):
        fixtures = {
            "test_in_test": "def test_it(self): os._exit(0)",
            "test_in_program": "def test_it(self): os.execvp('true', ['true'])",
            "test_in_set_up": """def setUp(self): os._exit(0)
    def test_it(self): self.fail()""",
            "test_in_class_set_up": """@classmethod
    def setUpClass(cls): os._exit(0)
    def test_it(self): self.fail()""",
            "test_in_class_tear_down": """@classmethod
    def tearDownClass(cls): os._exit(0)
    def test_it(self): self.fail()""",
        }
        result = self.run_suite(**{
            name: f"import os, unittest\nclass Sample(unittest.TestCase):\n    {body}\n"
            for name, body in fixtures.items()})
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("Ran 5 of 5 tests", result.stdout)
        self.assertIn("5 failed, 0 skipped", result.stdout)
        self.assertEqual(result.stdout.count("ended before the test had finished"), 5)

    def test_each_test_file_can_be_given_to_unittest_from_the_repository(self):
        # Each in a process of its own, where no other has changed the path.
        for file in sorted((REPOSITORY / "scripts/tests").glob("test_*.py")):
            with self.subTest(file=file.name):
                loaded = subprocess.run(
                    [sys.executable, "-c", f"import scripts.tests.{file.stem}"],
                    cwd=REPOSITORY, capture_output=True, text=True, timeout=60)
                self.assertEqual(loaded.returncode, 0, loaded.stderr)

    def test_a_suite_with_no_tests_does_not_pass(self):
        result = self.run_suite()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("Ran 0 of 0 tests", result.stdout)


if __name__ == "__main__":
    unittest.main()
