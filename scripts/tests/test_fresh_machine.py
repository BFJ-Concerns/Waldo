"""Exercise the fresh-machine tool's parsing, seed and command assembly without Docker."""
from importlib.machinery import SourceFileLoader
import importlib.util
import unittest.mock
from pathlib import Path
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().parents[1] / "fresh-machine" / "fresh-machine"


def load_tool():
    loader = SourceFileLoader("fresh_machine", str(SCRIPT))
    spec = importlib.util.spec_from_loader("fresh_machine", loader)
    module = importlib.util.module_from_spec(spec)
    loader.exec_module(module)
    return module


tool = load_tool()


class Options(unittest.TestCase):
    def test_run_defaults_to_the_unattended_agent_arguments(self):
        options = tool.parse_options(["run", "--out", "o", "--prompt", "p"])
        self.assertEqual(options.agent_args, ["--dangerously-skip-permissions"])
        self.assertEqual(options.timeout, 120)

    def test_agent_arguments_after_the_separator_replace_the_defaults(self):
        options = tool.parse_options(["run", "--out", "o", "--prompt", "p",
                                      "--", "--model", "opus"])
        self.assertEqual(options.agent_args, ["--model", "opus"])

    def test_run_refuses_a_malformed_environment_name(self):
        with self.assertRaises(SystemExit):
            tool.parse_options(["run", "--out", "o", "--prompt", "p", "--env", "A=B"])

    def test_read_refuses_a_relative_guest_path(self):
        with self.assertRaises(SystemExit):
            tool.parse_options(["read", "run", "home/user", "--to", "d"])

    def test_image_defaults_under_the_cache_home(self):
        with unittest.mock.patch.dict("os.environ", {"XDG_CACHE_HOME": "/cache"}):
            self.assertEqual(tool.default_image_dir(), Path("/cache/waldo-fresh-machine"))


class Seed(unittest.TestCase):
    def setUp(self):
        self.scratch = Path(tempfile.mkdtemp(prefix="fresh-machine-test-"))
        self.addCleanup(subprocess.run, ["rm", "-rf", str(self.scratch)])
        self.prompt = self.scratch / "prompt.md"
        self.prompt.write_text("Install Waldo.\n")

    def options(self, *extra):
        return tool.parse_options(["run", "--out", str(self.scratch / "run"),
                                   "--prompt", str(self.prompt), *extra])

    def test_the_seed_carries_prompt_arguments_environment_and_login(self):
        credentials = self.scratch / "credentials.json"
        credentials.write_text("{}")
        options = self.options("--claude-credentials", str(credentials),
                               "--env", "TOKEN", "--", "--model", "it's")
        seed = self.scratch / "seed"
        tool.write_seed(options, seed, {"TOKEN": "a b'c"})
        self.assertEqual((seed / "prompt").read_text(), "Install Waldo.\n")
        self.assertEqual((seed / "claude-args").read_text().splitlines(), ["--model", "it's"])
        self.assertEqual((seed / "claude-credentials.json").read_text(), "{}")
        sourced = subprocess.run(["bash", "-c", f"set -a; . {seed / 'env'}; printf %s \"$TOKEN\""],
                                 capture_output=True, text=True, check=True).stdout
        self.assertEqual(sourced, "a b'c")
        self.assertFalse((seed / "repository.git").exists())

    def test_an_unset_environment_variable_is_refused(self):
        with self.assertRaises(tool.Refusal):
            tool.write_seed(self.options("--env", "ABSENT"), self.scratch / "seed", {})

    def test_a_revision_is_served_at_the_readme_clone_url(self):
        seed = self.scratch / "seed"
        commit = tool.write_seed(self.options("--revision", "HEAD"), seed, {})
        head = subprocess.run(["git", "-C", str(seed / "repository.git"), "rev-parse", "main"],
                              capture_output=True, text=True, check=True).stdout.strip()
        self.assertEqual(head, commit)
        self.assertEqual((seed / "repository-url").read_text().strip(),
                         tool.clone_url(tool.REPOSITORY / "README.md"))

    def test_the_readme_names_a_clone_url(self):
        self.assertRegex(tool.clone_url(tool.REPOSITORY / "README.md"), r"^https://")


class Machine(unittest.TestCase):
    def test_the_seed_drive_is_second_and_read_only_and_the_machine_never_reboots(self):
        options = tool.parse_options(["run", "--out", "o", "--prompt", "p", "--cpus", "2"])
        command = tool.qemu_command(options, Path("/image"), Path("/run"))
        drives = [command[i + 1] for i, arg in enumerate(command) if arg == "-drive"]
        self.assertTrue(drives[0].startswith("file=/run/disk.qcow2,"))
        self.assertIn("readonly=on", drives[1])
        self.assertIn("-no-reboot", command)
        self.assertEqual(command[command.index("-smp") + 1], "2")

    def test_the_login_is_scrubbed_before_the_record_is_copied_out(self):
        script = tool.settle_command(Path("/image"), Path("/run"))[-1]
        for path in tool.GUEST_LOGIN_FILES:
            self.assertLess(script.index(f"rm {path}"), script.index("rdump"))

    def test_tool_containers_mount_each_directory_at_its_own_path(self):
        command = tool.tools_command(["true"], read_only=[Path("/image")],
                                     writable=[Path("/run")])
        self.assertIn("/image:/image:ro", command)
        self.assertIn("/run:/run", command)
        self.assertEqual(command[-2:], [tool.TOOLS_TAG, "true"])


class Settling(unittest.TestCase):
    def setUp(self):
        self.run_dir = Path(tempfile.mkdtemp(prefix="fresh-machine-test-"))
        self.addCleanup(subprocess.run, ["rm", "-rf", str(self.run_dir)])
        (self.run_dir / "disk.qcow2").write_text("overlay")
        (self.run_dir / "walkthrough").mkdir()
        self.commands = []

        def fake_run(command, **_):
            self.commands.append(command)
            if command[-2:] == [str(self.run_dir / tool.SETTLE_RAW),
                                  str(self.run_dir / tool.END_STATE)]:
                (self.run_dir / tool.END_STATE).write_text("standalone")
            else:
                (self.run_dir / tool.SETTLE_RAW).write_text("raw")
            return subprocess.CompletedProcess(command, 0)

        patcher = unittest.mock.patch.object(tool.subprocess, "run", fake_run)
        patcher.start()
        self.addCleanup(patcher.stop)

    def test_a_machine_that_removed_its_login_and_powered_off_keeps_its_overlay(self):
        (self.run_dir / "walkthrough" / "login-removed").write_text("")
        kept = tool.settle(Path("/image"), self.run_dir, {"stopped": "powered-off"})
        self.assertEqual(kept, "overlay")
        self.assertEqual((self.run_dir / tool.END_STATE).read_text(), "overlay")
        self.assertEqual(sorted(p.name for p in self.run_dir.iterdir()),
                         [tool.END_STATE, "walkthrough"])

    def test_a_machine_stopped_from_outside_keeps_the_scrubbed_copy(self):
        (self.run_dir / "walkthrough" / "login-removed").write_text("")
        kept = tool.settle(Path("/image"), self.run_dir, {"stopped": "timed-out"})
        self.assertEqual(kept, "standalone")
        self.assertEqual((self.run_dir / tool.END_STATE).read_text(), "standalone")
        self.assertEqual(sorted(p.name for p in self.run_dir.iterdir()),
                         [tool.END_STATE, "walkthrough"])

    def test_a_machine_whose_runner_left_the_login_keeps_the_scrubbed_copy(self):
        kept = tool.settle(Path("/image"), self.run_dir, {"stopped": "powered-off"})
        self.assertEqual(kept, "standalone")


class Directories(unittest.TestCase):
    def setUp(self):
        self.scratch = Path(tempfile.mkdtemp(prefix="fresh-machine-test-"))
        self.addCleanup(subprocess.run, ["rm", "-rf", str(self.scratch)])

    def test_a_run_refuses_a_directory_that_holds_anything(self):
        (self.scratch / "left").write_text("")
        with self.assertRaises(tool.Refusal):
            tool.prepare_run_dir(self.scratch)

    def test_a_run_takes_a_new_directory(self):
        self.assertTrue(tool.prepare_run_dir(self.scratch / "new").is_dir())

    def test_an_unbuilt_image_is_refused_with_the_build_command(self):
        with self.assertRaisesRegex(tool.Refusal, "fresh-machine build"):
            tool.load_image(self.scratch)


if __name__ == "__main__":
    unittest.main()
