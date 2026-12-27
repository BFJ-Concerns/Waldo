#!/usr/bin/env python3
"""Run the Python tests under scripts/tests, several at a time.

    run-python-tests.py [--jobs N] [--tests DIR]

Each test runs in a process of its own, so what one changes in its process, or
one that ends it, reaches no other. Tests still share the computer: one that
uses a fixed path, port or display of its own choosing can meet another there,
and one that builds the programs has to do it as built_programs.py does.

Each test starts in the root directory, which holds nothing of the repository,
so one that relies on the directory it is started in fails here.

What a test writes is printed under its name once it ends. The last line counts
the tests that ran, and the exit status is 0 only where every one passed or was
skipped. scripts/gate has the names of all the tests, of those that ended and of
what was skipped written to files as the run goes, so that it can account for
each test even where the run is cut short.
"""

import argparse
from collections import deque
import multiprocessing
import multiprocessing.connection
import os
from pathlib import Path
import sys
import tempfile
import time
import unittest


def tests_in(suite):
    for test in suite:
        if isinstance(test, unittest.TestSuite):
            yield from tests_in(test)
        else:
            yield test


def run_test(test, output, outcome):
    """Run one test, in the process started for it, and send how it went."""
    os.dup2(output.fileno(), 1)
    os.dup2(output.fileno(), 2)
    os.chdir("/")
    result = unittest.TestResult()
    # The suite is what runs the fixtures of the test's class and module.
    unittest.TestSuite([test]).run(result)
    faults = [f"{failed}\n{details}" for failed, details in result.errors + result.failures]
    faults += [f"{passed}\npassed, and was expected to fail"
               for passed in result.unexpectedSuccesses]
    outcome.send((faults, [(skipped.id(), " ".join(reason.split()))
                           for skipped, reason in result.skipped]))


class RunningTest:
    """A test in its process. `outcome` can be read once it has ended."""

    def __init__(self, processes, test):
        self.name = test.id()
        self._started = time.monotonic()
        self._output = tempfile.TemporaryFile()
        self.outcome, sender = processes.Pipe(duplex=False)
        self._process = processes.Process(target=run_test, args=(test, self._output, sender))
        self._process.start()
        # Held here too, it would hide that the process ended without a word.
        sender.close()

    def finish(self):
        """What went wrong, what was skipped, what was written and the seconds taken."""
        try:
            faults, skips = self.outcome.recv()
        except (EOFError, OSError):  # It ended before it had sent the whole.
            faults, skips = [f"{self.name}\nits process ended before the test had finished"], []
        self.outcome.close()
        self._process.join()
        status = self._process.exitcode
        if status != 0:
            ending = f"signal {-status}" if status < 0 else f"exit status {status}"
            faults.append(f"{self.name}\nits process ended with {ending}")
        self._output.seek(0)
        written = self._output.read().decode(errors="replace")
        self._output.close()
        return faults, skips, written, time.monotonic() - self._started


def note(path, *lines):
    if path is not None:
        with open(path, "a", encoding="utf-8") as notes:
            notes.writelines(f"{line}\n" for line in lines)


def run_all(tests, options):
    """Run the tests, print how each went, and return whether all is well."""
    # A forked process has the tests as they were found, with nothing to
    # import or look up again. This one has a single thread, so it may fork.
    processes = multiprocessing.get_context("fork")
    started = time.monotonic()
    waiting, running = deque(tests), {}
    ran, skipped, failed = 0, 0, []
    while waiting or running:
        while waiting and len(running) < options.jobs:
            test = RunningTest(processes, waiting.popleft())
            running[test.outcome] = test
        for ended in multiprocessing.connection.wait(list(running)):
            test = running.pop(ended)
            faults, skips, written, seconds = test.finish()
            ran += 1
            skipped += bool(skips)
            if faults:
                failed.append(test.name)
            note(options.omissions, *(f"Omitted {name} ({reason})" for name, reason in skips))
            note(options.ended, test.name)
            verdict = "FAILED" if faults else "skipped" if skips else "ok"
            print(f"{test.name} ... {verdict} ({seconds:.1f}s)")
            for name, reason in skips:
                print(f"  skipped {name}: {reason}")
            if written:
                print(written, end="" if written.endswith("\n") else "\n")
            for fault in faults:
                print(f"{'=' * 70}\nFAILED: {fault.rstrip()}\n{'=' * 70}")
            sys.stdout.flush()
    for name in failed:
        print(f"FAILED: {name}")
    print(f"Ran {ran} of {len(tests)} tests in {time.monotonic() - started:.1f}s, "
          f"up to {options.jobs} at a time: {len(failed)} failed, {skipped} skipped",
          flush=True)
    return ran == len(tests) > 0 and not failed


def job_count(text):
    jobs = int(text)
    if jobs < 1:
        raise ValueError(text)
    return jobs


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--jobs", type=job_count, metavar="N",
                        default=min(len(os.sched_getaffinity(0)), 12),
                        help="how many tests to run at a time (default: one for each"
                             " processor, and 12 at most)")
    parser.add_argument("--tests", type=Path, metavar="DIR",
                        default=Path(__file__).resolve().parent / "tests",
                        help="where the test_*.py files are")
    parser.add_argument("--found", metavar="FILE", help="write every test's name here first")
    parser.add_argument("--ended", metavar="FILE", help="add a test's name here as it ends")
    parser.add_argument("--omissions", metavar="FILE", help="add what was skipped here, with why")
    options = parser.parse_args()

    # A module that does not import is found as a test that fails.
    tests = list(tests_in(unittest.defaultTestLoader.discover(str(options.tests.resolve()))))
    if options.found is not None:
        Path(options.found).write_text("".join(f"{test.id()}\n" for test in tests))
    return 0 if run_all(tests, options) else 1


if __name__ == "__main__":
    sys.exit(main())
