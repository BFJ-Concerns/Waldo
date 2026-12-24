"""Exercise the conformance container launcher's command assembly without Docker."""
from importlib.machinery import SourceFileLoader
import importlib.util
from pathlib import Path
import contextlib
import io
import subprocess
import tempfile
import unittest
from unittest import mock

SCRIPT = Path(__file__).resolve().parents[1] / "conformance-container" / "conformance-container"


def load_tool():
    loader = SourceFileLoader("conformance_container", str(SCRIPT))
    spec = importlib.util.spec_from_loader("conformance_container", loader)
    module = importlib.util.module_from_spec(spec)
    loader.exec_module(module)
    return module


tool = load_tool()


def volumes(command):
    return [command[index + 1] for index, argument in enumerate(command)
            if argument == "--volume"]


class Container(unittest.TestCase):
    def test_the_container_gets_no_host_device_and_no_privileged_mode(self):
        command = tool.container_command("c", [Path("/src")], Path("/out"))
        self.assertNotIn("--privileged", command)
        self.assertFalse(any(argument.startswith("--device") for argument in command))
        self.assertIn("--cgroupns=private", command)

    def test_the_checkout_is_read_only_and_only_the_staging_directory_writable(self):
        command = tool.container_command("c", [Path("/src"), Path("/git")], Path("/out/.e.x"))
        self.assertEqual(volumes(command),
                         ["/src:/src:ro", "/git:/git:ro", "/out/.e.x:/evidence"])

    def test_evidence_beside_a_container_mount_gets_a_destination_of_its_own(self):
        # /tmp is the container's own tmpfs, and the checkout is mounted
        # read-only, so neither may be mounted again at its own path.
        for parent in (Path("/tmp"), Path("/src")):
            command = tool.container_command("c", [Path("/src")], parent)
            destinations = [volume.split(":")[1] for volume in volumes(command)]
            destinations += [command[index + 1].split(":")[0]
                             for index, argument in enumerate(command) if argument == "--tmpfs"]
            self.assertEqual(len(destinations), len(set(destinations)), parent)

    def test_options_after_the_separator_reach_the_campaign(self):
        options = tool.parse_options(["out", "--", "--skip-legacy", "--seed", "7"])
        command = tool.campaign_command(Path("/out/e"), Path("/home/e"), options.campaign_args)
        self.assertEqual(command[-3:], ["--skip-legacy", "--seed", "7"])
        self.assertEqual(command[2:5],
                         [str(tool.REPOSITORY / "target/debug/waldo-verification"),
                          "final-campaign", "/out/e"])


class Build(unittest.TestCase):
    def test_the_example_build_names_no_package_whose_binaries_are_needed(self):
        example = [command for command in tool.BUILD_COMMANDS if "--example" in command]
        self.assertEqual(len(example), 1)
        packages = {example[0][index + 1] for index, argument in enumerate(example[0])
                    if argument == "-p"}
        self.assertEqual(packages, {"waldo-private-desktop"})

    def test_every_build_writes_where_the_campaign_runs_from(self):
        for command in tool.BUILD_COMMANDS:
            index = command.index("--target-dir")
            self.assertEqual(command[index + 1], str(tool.TARGET))
        self.assertTrue(tool.campaign_command(Path("/e"), Path("/e"), [])[0].startswith(str(tool.TARGET)))

    def test_every_binary_the_campaign_runs_is_built(self):
        packages = {command[index + 1] for command in tool.BUILD_COMMANDS
                    if "--example" not in command
                    for index, argument in enumerate(command) if argument == "-p"}
        self.assertLessEqual({"waldo-verification", "waldo-service", "waldo-mcp", "waldo-cli"},
                             packages)


class Refusals(unittest.TestCase):
    def test_an_existing_evidence_directory_is_refused_before_anything_is_built(self):
        with tempfile.TemporaryDirectory() as existing:
            options = tool.parse_options([existing])
            built = []
            original = tool.build_waldo
            tool.build_waldo = lambda: built.append(True)
            try:
                with self.assertRaises(tool.Refusal):
                    tool.run(options)
            finally:
                tool.build_waldo = original
            self.assertEqual(built, [])

    def test_root_is_refused_before_anything_is_built(self):
        with tempfile.TemporaryDirectory() as parent, \
                mock.patch.object(tool.os, "getuid", return_value=0), \
                mock.patch.object(tool, "build_waldo") as build:
            with self.assertRaises(tool.Refusal):
                tool.run(tool.parse_options([str(Path(parent, "evidence"))]))
            build.assert_not_called()
            self.assertEqual(list(Path(parent).iterdir()), [])


class Launch(unittest.TestCase):
    def test_a_launch_builds_runs_the_campaign_and_removes_the_container(self):
        commands = []

        def docker(command, **_options):
            commands.append(command)
            if command[:2] == ["docker", "exec"] and "final-campaign" in command:
                # The campaign writes its evidence through the staging mount.
                staged = Path(command[command.index("final-campaign") + 1])
                staging = Path(next(volume for run in commands if run[:2] == ["docker", "run"]
                                    for volume in volumes(run) if volume.endswith(":/evidence"))
                               .split(":")[0])
                (staging / staged.name).mkdir()
                (staging / staged.name / "summary.json").write_text("{}")
                return subprocess.CompletedProcess(command, 1)
            elif command[:2] == ["git", "-C"]:
                return subprocess.CompletedProcess(command, 0, stdout="")
            return subprocess.CompletedProcess(command, 0, stdout="", stderr="")

        with tempfile.TemporaryDirectory() as parent, \
                mock.patch.object(tool.subprocess, "run", side_effect=docker), \
                mock.patch.object(tool.os, "getuid", return_value=1000), \
                mock.patch.object(tool.os, "getgid", return_value=1000):
            evidence = Path(parent, "evidence")
            status = tool.run(tool.parse_options([str(evidence)]))

            self.assertEqual(status, 1)
            self.assertEqual(sorted(path.name for path in Path(parent).iterdir()), ["evidence"])
            self.assertTrue((evidence / "summary.json").exists())
        self.assertEqual(commands[:2], list(tool.BUILD_COMMANDS))
        campaign = next(command for command in commands if "final-campaign" in command)
        self.assertIn("DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus", campaign)
        # The verdict names the directory the caller will find, not the mount.
        reported = campaign[campaign.index("--reported-evidence-directory") + 1]
        self.assertEqual(reported, str(evidence))
        self.assertEqual(commands[-1][:3], ["docker", "rm", "--force"])


class Housekeeping(unittest.TestCase):
    def test_a_git_directory_with_a_space_stays_one_path(self):
        found = subprocess.CompletedProcess([], 0, stdout="/a b/.git\n/a b/.git\n")
        with mock.patch.object(tool.subprocess, "run", return_value=found):
            self.assertEqual(tool.git_directories(), [Path("/a b/.git"), Path("/a b/.git")])

    def test_a_container_left_behind_is_reported(self):
        failed = subprocess.CompletedProcess([], 1, stderr="Error: daemon not responding\n")
        stderr = io.StringIO()
        with mock.patch.object(tool.subprocess, "run", return_value=failed), \
                contextlib.redirect_stderr(stderr):
            tool.remove_container("c")
        self.assertIn("container c was not removed", stderr.getvalue())

    def test_a_container_that_never_started_is_not_reported(self):
        absent = subprocess.CompletedProcess([], 1, stderr="Error: No such container: c\n")
        stderr = io.StringIO()
        with mock.patch.object(tool.subprocess, "run", return_value=absent), \
                contextlib.redirect_stderr(stderr):
            tool.remove_container("c")
        self.assertEqual(stderr.getvalue(), "")

    def test_a_readiness_check_that_hangs_is_tried_again(self):
        answers = [subprocess.TimeoutExpired("docker", 10), subprocess.CompletedProcess([], 0)]

        def run(*_arguments, **_options):
            answer = answers.pop(0)
            if isinstance(answer, Exception):
                raise answer
            return answer

        with mock.patch.object(tool.subprocess, "run", side_effect=run), \
                mock.patch.object(tool.time, "sleep"):
            tool.wait_until("c", "true", "check")
        self.assertEqual(answers, [])


if __name__ == "__main__":
    unittest.main()
