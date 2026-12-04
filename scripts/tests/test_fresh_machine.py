"""Exercise the fresh-machine tool's parsing, seed and command assembly without Docker."""
from importlib.machinery import SourceFileLoader
import importlib.util
import unittest.mock
from pathlib import Path
import os
import shutil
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


@unittest.skipUnless(shutil.which("mke2fs") and shutil.which("debugfs")
                     and shutil.which("e2fsck"), "needs e2fsprogs")
class DiskScripts(unittest.TestCase):
    """Run the settle and read scripts against a real ext4 disk, with only
    qemu-img stood in for, under paths holding spaces."""

    SECRET = "fresh-machine-login-7f3a91c2"

    def setUp(self):
        self.scratch = Path(tempfile.mkdtemp(prefix="fresh-machine test "))
        self.addCleanup(subprocess.run, ["rm", "-rf", str(self.scratch)])
        tree = self.scratch / "guest tree"
        record = tree / "var/lib/walkthrough"
        (record / "seed").mkdir(parents=True)
        (record / "transcript.jsonl").write_text("{}\n")
        (record / "seed" / "env").write_text(f"TOKEN={self.SECRET}\n")
        (tree / "home/user/.claude").mkdir(parents=True)
        (tree / "home/user/.claude/.credentials.json").write_text(
            f'{{"accessToken": "{self.SECRET}"}}')
        self.run_dir = self.scratch / "run with space"
        self.run_dir.mkdir()
        subprocess.run(["mke2fs", "-q", "-F", "-t", "ext4", "-d", str(tree),
                        str(self.run_dir / "disk.qcow2"), "8M"], check=True)
        stubs = self.scratch / "stubs"
        stubs.mkdir()
        qemu_img = stubs / "qemu-img"
        # `qemu-img convert -O raw SOURCE TARGET`: the test disk is raw already.
        qemu_img.write_text('#!/bin/sh\ncp "$4" "$5"\n')
        qemu_img.chmod(0o755)
        self.env = {**os.environ, "PATH": f"{stubs}:{os.environ['PATH']}"}

    def sh(self, script):
        return subprocess.run(["sh", "-c", script], env=self.env,
                              capture_output=True, text=True)

    def guest_has(self, disk, path):
        said = subprocess.run(["debugfs", "-R", f'stat "{path}"', str(disk)],
                              capture_output=True, text=True)
        return "File not found" not in said.stdout + said.stderr

    def test_settling_copies_the_record_out_and_leaves_no_login_on_the_disk(self):
        settled = self.sh(tool.settle_command(Path("/image"), self.run_dir)[-1])
        self.assertEqual(settled.returncode, 0, settled.stderr)
        record = self.run_dir / "walkthrough"
        self.assertEqual((record / "transcript.jsonl").read_text(), "{}\n")
        self.assertFalse((record / "seed" / "env").exists())
        work = self.run_dir / tool.SETTLE_RAW
        for path in tool.GUEST_LOGIN_FILES:
            self.assertFalse(self.guest_has(work, path), path)
        self.assertNotIn(self.SECRET.encode(), work.read_bytes())
        self.assertTrue(self.guest_has(work, "/var/lib/walkthrough/transcript.jsonl"))

    def test_reading_copies_into_a_destination_with_a_space(self):
        destination = self.scratch / "read with space"
        destination.mkdir()
        script = tool.read_script(self.run_dir / "disk.qcow2", self.run_dir / "read.raw",
                                  ["/var/lib/walkthrough/transcript.jsonl"], destination)
        read = self.sh(script)
        self.assertEqual(read.returncode, 0, read.stderr)
        self.assertEqual((destination / "transcript.jsonl").read_text(), "{}\n")
        self.assertFalse((self.run_dir / "read.raw").exists())

    def test_reading_a_path_the_disk_lacks_fails_with_debugfs_s_reason(self):
        destination = self.scratch / "read"
        destination.mkdir()
        script = tool.read_script(self.run_dir / "disk.qcow2", self.run_dir / "read.raw",
                                  ["/var/lib/walkthrough", "/no such path"], destination)
        read = self.sh(script)
        self.assertNotEqual(read.returncode, 0)
        self.assertIn("File not found", read.stderr)
        self.assertFalse((self.run_dir / "read.raw").exists())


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

    def test_a_path_docker_or_debugfs_cannot_be_given_is_refused(self):
        for name in ("a:b", 'a"b', "a\nb"):
            with self.assertRaises(tool.Refusal, msg=name):
                tool.prepare_run_dir(self.scratch / name)

    def test_a_qemu_drive_path_doubles_its_commas(self):
        options = tool.parse_options(["run", "--out", "o", "--prompt", "p"])
        command = tool.qemu_command(options, Path("/image"), Path("/a,b"))
        self.assertIn("file=/a,,b/disk.qcow2,if=virtio,format=qcow2,discard=unmap", command)

    def test_an_unbuilt_image_is_refused_with_the_build_command(self):
        with self.assertRaisesRegex(tool.Refusal, "fresh-machine build"):
            tool.load_image(self.scratch)


if __name__ == "__main__":
    unittest.main()
