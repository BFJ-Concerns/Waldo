"""Exercise the fresh-machine tool's parsing, seed and command assembly without Docker."""
from importlib.machinery import SourceFileLoader
import importlib.util
import json
import unittest.mock
from pathlib import Path
import os
import shutil
import signal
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


class DiskScripts(unittest.TestCase):
    """Run the settle and read scripts against a real ext4 disk, with only
    qemu-img stood in for, under paths holding spaces."""

    SECRET = "fresh-machine-login-7f3a91c2"

    @classmethod
    def setUpClass(cls):
        missing = [name for name in ("mke2fs", "debugfs", "e2fsck") if not shutil.which(name)]
        if missing:
            raise RuntimeError(f"Install e2fsprogs for the disk tests (missing {', '.join(missing)})")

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
        self.stubs = stubs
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
        settled = self.sh(tool.settle_script(self.run_dir))
        self.assertEqual(settled.returncode, 0, settled.stderr)
        record = self.run_dir / "walkthrough"
        self.assertEqual((record / "transcript.jsonl").read_text(), "{}\n")
        self.assertFalse((record / "seed" / "env").exists())
        work = self.run_dir / tool.SETTLE_RAW
        for path in ("/home/user/.claude/.credentials.json", "/var/lib/walkthrough/seed/env"):
            self.assertFalse(self.guest_has(work, path), path)
        self.assertNotIn(self.SECRET.encode(), work.read_bytes())
        self.assertTrue(self.guest_has(work, "/var/lib/walkthrough/transcript.jsonl"))

    def test_retained_disk_comes_from_the_host_scrub_even_with_a_guest_marker(self):
        # The fixture disk holds the login despite claiming its removal.
        subprocess.run(["debugfs", "-w", "-R",
                        "write /dev/null /var/lib/walkthrough/login-removed",
                        str(self.run_dir / "disk.qcow2")], check=True, capture_output=True)

        def run_tools(command, **_):
            result = subprocess.run(command, env=self.env, capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)

        with unittest.mock.patch.object(tool, "run_tools", run_tools):
            tool.settle(Path("/image"), self.run_dir)

        record = self.run_dir / "walkthrough"
        self.assertTrue((record / "login-removed").is_file())
        kept = self.run_dir / tool.END_STATE
        self.assertNotIn(self.SECRET.encode(), kept.read_bytes())
        for path in tool.GUEST_LOGIN_FILES:
            self.assertFalse(self.guest_has(kept, path), path)

    def test_unconfirmed_login_removal_fails_before_the_record_is_copied(self):
        debugfs = self.stubs / "debugfs"
        debugfs.write_text(
            '#!/bin/sh\nif [ "$1" = -w ]; then exit 0; fi\n'
            f'exec "{shutil.which("debugfs")}" "$@"\n')
        debugfs.chmod(0o755)
        settled = self.sh(tool.settle_script(self.run_dir))
        self.assertNotEqual(settled.returncode, 0)
        self.assertIn("Could not confirm removal", settled.stderr)
        self.assertFalse((self.run_dir / "walkthrough").exists())

    def test_reading_copies_into_a_destination_with_a_space(self):
        destination = self.scratch / "read with space"
        destination.mkdir()
        script = tool.read_script(self.run_dir / "disk.qcow2", self.run_dir / "read.raw",
                                  ["/var/lib/walkthrough/transcript.jsonl"], destination)
        read = self.sh(script)
        self.assertEqual(read.returncode, 0, read.stderr)
        self.assertEqual((destination / "transcript.jsonl").read_text(), "{}\n")
        self.assertFalse((self.run_dir / "read.raw").exists())

    def test_read_leaves_an_existing_read_raw_alone(self):
        (self.run_dir / "disk.qcow2").rename(self.run_dir / "end-state.qcow2")
        (self.run_dir / "machine.json").write_text('{"end_state": "standalone"}')
        unrelated = self.run_dir / "read.raw"
        unrelated.write_text("keep")
        destination = self.scratch / "read"
        options = tool.parse_options(["read", str(self.run_dir),
                                      "/var/lib/walkthrough/transcript.jsonl",
                                      "--to", str(destination)])

        with (unittest.mock.patch.object(tool, "tools_command", lambda command, **_: command),
              unittest.mock.patch.dict(os.environ, self.env)):
            tool.read(options)
        self.assertEqual(unrelated.read_text(), "keep")
        self.assertEqual((destination / "transcript.jsonl").read_text(), "{}\n")
        self.assertEqual(sorted(p.name for p in self.run_dir.iterdir()),
                         ["end-state.qcow2", "machine.json", "read.raw"])

    def test_reading_a_path_the_disk_lacks_fails_with_debugfs_s_reason(self):
        destination = self.scratch / "read"
        destination.mkdir()
        script = tool.read_script(self.run_dir / "disk.qcow2", self.run_dir / "read.raw",
                                  ["/var/lib/walkthrough", "/no such path"], destination)
        read = self.sh(script)
        self.assertNotEqual(read.returncode, 0)
        self.assertIn("File not found", read.stderr)
        self.assertFalse((self.run_dir / "read.raw").exists())


class Build(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory(prefix="fresh-machine-build-")
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        self.image = self.root / "image"
        self.options = tool.parse_options(["build", "--image", str(self.image)])

    @staticmethod
    def export_image(args):
        if "--output" in args:
            dest = Path(args[-1].split("dest=", 1)[1])
            dest.mkdir()
            for name in ("disk.qcow2", "vmlinuz", "initramfs.img"):
                (dest / name).touch()

    def test_rebuild_only_replaces_an_image_the_launcher_recognises(self):
        for name in ("image.new", "image.old"):
            (self.root / name).mkdir()
            (self.root / name / "keep").write_text(name)
        with unittest.mock.patch.object(tool, "docker_build", self.export_image):
            tool.build(self.options)
            first = tool.load_image(self.image)[1]["id"]
            tool.build(self.options)
        self.assertNotEqual(tool.load_image(self.image)[1]["id"], first)
        for name in ("image.new", "image.old"):
            self.assertEqual((self.root / name / "keep").read_text(), name)
        self.assertEqual(sorted(p.name for p in self.root.iterdir()),
                         ["image", "image.new", "image.old"])

    def test_build_refuses_an_image_directory_containing_an_extra_file(self):
        with unittest.mock.patch.object(tool, "docker_build", self.export_image):
            tool.build(self.options)
        extra = self.image / "keep"
        extra.write_text("user data")
        with unittest.mock.patch.object(tool, "docker_build") as docker:
            with self.assertRaisesRegex(tool.Refusal, "already exists"):
                tool.build(self.options)
            docker.assert_not_called()
        self.assertEqual(extra.read_text(), "user data")

    def test_build_refuses_a_symlink_even_when_it_points_to_a_built_image(self):
        with unittest.mock.patch.object(tool, "docker_build", self.export_image):
            tool.build(self.options)
        moved = self.image.rename(self.root / "real-image")
        self.image.symlink_to(moved)
        with self.assertRaisesRegex(tool.Refusal, "already exists"):
            tool.build(self.options)
        self.assertEqual(tool.load_image(self.image)[0], moved)

    def test_build_refuses_a_directory_with_a_bogus_manifest(self):
        with unittest.mock.patch.object(tool, "docker_build", self.export_image):
            tool.build(self.options)
        manifest = self.image / "manifest.json"
        manifest.write_text('{"id": "unrelated"}')
        with self.assertRaisesRegex(tool.Refusal, "already exists"):
            tool.build(self.options)
        self.assertEqual(manifest.read_text(), '{"id": "unrelated"}')

    def test_failed_export_preserves_the_old_image_and_removes_staging(self):
        with unittest.mock.patch.object(tool, "docker_build", self.export_image):
            tool.build(self.options)
        first = tool.load_image(self.image)[1]["id"]

        def fail_after_export(args):
            self.export_image(args)
            if "--output" in args:
                raise subprocess.CalledProcessError(1, ["docker", "build"])

        with unittest.mock.patch.object(tool, "docker_build", fail_after_export):
            with self.assertRaises(subprocess.CalledProcessError):
                tool.build(self.options)
        self.assertEqual(tool.load_image(self.image)[1]["id"], first)
        self.assertEqual(list(self.root.iterdir()), [self.image])

    def test_failed_publication_restores_the_old_image(self):
        with unittest.mock.patch.object(tool, "docker_build", self.export_image):
            tool.build(self.options)
        first = tool.load_image(self.image)[1]["id"]
        rename = Path.rename

        def fail_publishing(path, target):
            if path.name == "image" and path != self.image:
                raise OSError("publish failed")
            return rename(path, target)

        with (unittest.mock.patch.object(tool, "docker_build", self.export_image),
              unittest.mock.patch.object(Path, "rename", fail_publishing)):
            with self.assertRaisesRegex(OSError, "publish failed"):
                tool.build(self.options)
        self.assertEqual(tool.load_image(self.image)[1]["id"], first)
        self.assertEqual(list(self.root.iterdir()), [self.image])


class RunFailures(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory(prefix="fresh-machine-run-")
        self.addCleanup(scratch.cleanup)
        self.out = Path(scratch.name) / "run"
        self.args = ["run", "--out", str(self.out), "--prompt", "unused"]
        for method, replacement in [
            ("load_image", unittest.mock.Mock(return_value=(Path("/image"), {"id": "base"}))),
            ("ensure_tools", unittest.mock.Mock()),
            ("start_machine", self.stopped_machine),
        ]:
            patcher = unittest.mock.patch.object(tool, method, replacement)
            patcher.start()
            self.addCleanup(patcher.stop)

    def stopped_machine(self, options, image, run_dir, machine):
        (run_dir / "seed.img").write_text("seed login")
        (run_dir / "disk.qcow2").write_text("login")
        (run_dir / "console.log").write_text("serial console")
        machine["stopped"] = "powered-off"

    def test_failed_collection_removes_every_disk_and_records_the_stop(self):
        for stage in ("scrub", "qcow2-conversion"):
            with self.subTest(stage=stage):
                out = self.out.with_name(stage)
                args = ["run", "--out", str(out), "--prompt", "unused"]

                def fail(command, **kwargs):
                    if command[-1] == str(out / tool.END_STATE):
                        (out / tool.END_STATE).write_text("partial conversion")
                    else:
                        (out / tool.SETTLE_RAW).write_text("unscrubbed copy")
                        if stage == "qcow2-conversion":
                            return subprocess.CompletedProcess(command, 0)
                    raise subprocess.CalledProcessError(1, [stage])

                with unittest.mock.patch.object(tool, "run_tools", fail):
                    self.assertEqual(tool.main(args), 1)
                self.assertEqual(sorted(p.name for p in out.iterdir()),
                                 ["console.log", "machine.json"])
                machine = json.loads((out / "machine.json").read_text())
                self.assertEqual(machine["stopped"], "powered-off")
                self.assertEqual(machine["collection"], "failed")
                self.assertIn("stopped_at", machine)
                self.assertNotIn("end_state", machine)

    def test_the_host_records_a_run_that_could_not_start(self):
        with unittest.mock.patch.object(tool, "ensure_tools", side_effect=OSError("no Docker")):
            self.assertEqual(tool.main(self.args), 1)
        machine = json.loads((self.out / "machine.json").read_text())
        self.assertEqual(machine["stopped"], "not-started")
        self.assertEqual(machine["collection"], "not-attempted")
        self.assertNotIn("end_state", machine)

    def test_the_host_reports_guest_seed_failure_and_keeps_the_scrubbed_disk(self):
        with unittest.mock.patch.object(tool, "settle", self.collect_seed_failure):
            self.assertEqual(tool.main(self.args), 1)
        machine = json.loads((self.out / "machine.json").read_text())
        self.assertEqual(machine["stopped"], "seed-failed")
        self.assertEqual(machine["end_state"], "standalone")
        self.assertFalse((self.out / "disk.qcow2").exists())

    def test_a_seed_failure_marker_cannot_override_the_timeout(self):
        def time_out(options, image, run_dir, machine):
            self.stopped_machine(options, image, run_dir, machine)
            machine["stopped"] = "timed-out"

        with (unittest.mock.patch.object(tool, "start_machine", time_out),
              unittest.mock.patch.object(tool, "settle", self.collect_seed_failure)):
            self.assertEqual(tool.main(self.args), 0)
        machine = json.loads((self.out / "machine.json").read_text())
        self.assertEqual(machine["stopped"], "timed-out")
        self.assertEqual(machine["collection"], "complete")

    def test_an_existing_empty_output_directory_is_made_private_before_launch(self):
        self.out.mkdir()
        self.out.chmod(0o777)

        def collect(image, out):
            self.assertEqual(out.stat().st_mode & 0o777, 0o700)
            (out / tool.END_STATE).touch()

        with unittest.mock.patch.object(tool, "settle", collect):
            self.assertEqual(tool.main(self.args), 0)

    def test_sigterm_during_collection_removes_partial_disks_and_preserves_stop(self):
        def collect(image, out):
            self.assertFalse((out / "seed.img").exists())
            (out / tool.SETTLE_RAW).write_text("partial raw")
            (out / tool.END_STATE).write_text("partial conversion")
            signal.raise_signal(signal.SIGTERM)

        with unittest.mock.patch.object(tool, "settle", collect):
            self.assertEqual(tool.main(self.args), 128 + signal.SIGTERM)
        machine = json.loads((self.out / "machine.json").read_text())
        self.assertEqual(machine["stopped"], "powered-off")
        self.assertEqual(machine["collection"], "interrupted")
        self.assertEqual(machine["interrupted_by"], "SIGTERM")
        self.assertNotIn("end_state", machine)
        self.assertEqual(sorted(p.name for p in self.out.iterdir()),
                         ["console.log", "machine.json"])

    @staticmethod
    def collect_seed_failure(image, out):
        (out / "walkthrough").mkdir()
        (out / "walkthrough" / "seed-failed").touch()
        (out / tool.END_STATE).write_text("scrubbed copy")


class RunInterruption(unittest.TestCase):
    def test_sigterm_stops_the_vm_before_removing_its_seed_and_disk(self):
        with tempfile.TemporaryDirectory(prefix="fresh-machine-signal-") as scratch:
            root = Path(scratch)
            out = root / "run"
            prompt = root / "prompt"
            prompt.write_text("Test prompt")
            args = ["run", "--out", str(out), "--prompt", str(prompt)]
            active = {}

            def docker(command, **_):
                match command[1]:
                    case "create":
                        active[command[3]] = command
                    case "start":
                        created = active[command[-1]]
                        if "mke2fs" in created:
                            # Check the mode after the same mkfs command Docker runs.
                            subprocess.run(created[created.index("mke2fs"):], check=True)
                        elif "qemu-img" in created:
                            (out / "disk.qcow2").touch()
                        else:
                            self.assertIn("qemu-system-x86_64", created)
                            self.assertEqual((out / "seed.img").stat().st_mode & 0o777, 0o600)
                            signal.raise_signal(signal.SIGTERM)
                    case "rm":
                        created = active.pop(command[-1])
                        if "qemu-system-x86_64" in created:
                            self.assertTrue((out / "seed.img").is_file())
                            self.assertTrue((out / "disk.qcow2").is_file())
                            # A second signal during removal must leave cleanup running.
                            signal.raise_signal(signal.SIGTERM)
                return subprocess.CompletedProcess(command, 0, "", "")

            real_subprocess_run = subprocess.run

            def run(command, **kwargs):
                if command[0] == "docker":
                    return docker(command, **kwargs)
                return real_subprocess_run(command, **kwargs)

            with (unittest.mock.patch.object(tool, "load_image",
                                            return_value=(root, {"id": "base"})),
                  unittest.mock.patch.object(tool, "ensure_tools"),
                  unittest.mock.patch.object(tool.subprocess, "run", run)):
                self.assertEqual(tool.main(args), 128 + signal.SIGTERM)
            self.assertEqual(active, {})
            self.assertEqual(list(out.iterdir()), [out / "machine.json"])
            machine = json.loads((out / "machine.json").read_text())
            self.assertEqual(machine["stopped"], "qemu-interrupted")
            self.assertEqual(machine["collection"], "not-attempted")
            self.assertEqual(machine["interrupted_by"], "SIGTERM")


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
