---
description: Building Waldo from source and running the gate, the live, private desktop and outside-in tests that prove a build
---

# Building and testing Waldo

This page covers building Waldo from source and running the tests that
prove a build: the gate, the tests that need a live desktop or a private
desktop, and the outside-in verification.

## Building

```sh
cargo build --workspace
```

This needs Rust 1.88 or later, a C compiler and the libxkbcommon
development headers.

## The gate

`scripts/gate` runs these stages in order:

- `cargo fmt --check`
- `cargo check`
- Clippy with warnings denied
- `systemd-analyze --user verify` on the service file
- `cargo test --workspace`
- the Qt fixture test, where Python 3 has PySide6
- private desktop tests with available prerequisites
- live-session tests on Niri
- the Python tests under `scripts/tests`
- a check that every test Cargo ignored was run, omitted for a missing
  prerequisite or is listed as opt-in

It stops at the first stage that fails. `scripts/gate --all` continues
through every stage after a failure and names the stages that failed, and
`scripts/gate --check` runs every stage except the tests. Individual
ignored test invocations have five minutes, including any compilation.
The Python suite has ten minutes and the disposable session stage has
twenty minutes.

The final test summary names each test left out and why: a missing
prerequisite, a Python skip, or a stage, a failed check or an interruption
that ended the run before it, and each Python test that had not finished where
the Python suite was cut short. The workspace suite and the Python suite are
each named as a whole where they never started, and so is the rest of the
workspace suite where it ran out of time. The summary includes what the
disposable session left out. The live clipboard tests are opt-in and are
named separately.

On a machine without a Niri session, run `scripts/gate --all` from the
repository root. The gate starts a disposable Niri on Xvfb with its own
D-Bus session and AT-SPI registry, then closes it after the session tests
finish. It needs Niri, Xvfb, D-Bus, AT-SPI and a running systemd user
manager. A failure to start the session fails the gate. With `--all`,
the Python launcher suite still runs without Niri if the disposable
session fails before the suite can run. The installer readiness test
that needs Niri is skipped in that case. The full gate
keeps temporary test files under a short path so nested desktop sockets
fit Linux's Unix socket limit. The gate uses `TMPDIR` as the parent when
it is absolute and at most 22 bytes, and uses `/tmp` otherwise.

The Python suite runs with `python3`, or the interpreter
`WALDO_GATE_PYTHON` names. `scripts/run-python-tests.py` runs it by itself:
one test for each processor at a time, 12 at most, or as many as `--jobs`
says. Each test has a process of its own and starts in the root directory. Its
last line counts the tests that ran, those that failed and those skipped. Each
file under `scripts/tests` can also be run alone, from any directory. The
gate's summary names each skipped fixture window test and its missing
prerequisite. Set `WALDO_GATE_REQUIRE_FIXTURE_WINDOWS=1` and
`WALDO_GATE_REQUIRE_PRIVATE_DESKTOPS=1` to make missing fixture window or
private desktop prerequisites fail the gate. The first covers PySide6 for
the Qt fixture test too. The hosted gate sets both flags, so missing
prerequisites for those tests fail CI.

## Tests that need a live desktop

Cargo reports the live-session tests as ignored in the workspace suite.
The gate uses your Niri session when both `NIRI_SOCKET` and
`WAYLAND_DISPLAY` are set. The AT-SPI test also needs
`DBUS_SESSION_BUS_ADDRESS`. The gate names any missing variables for
an omitted test. Run `scripts/gate --session-tests --all` to run the
live-session and Python launcher tests on their own, or run individual
Cargo targets with `--ignored` after Cargo's `--`.

The live clipboard tests are ignored by default. Run them inside the Niri
session with an empty clipboard:

```sh
cargo test -p waldo-clipboard --lib live_ -- --ignored
cargo test -p waldo-clipboard --test live_session -- --ignored
cargo test -p waldo-service --test live_clipboard -- --ignored
```

These include reads against test owners that temporarily take the clipboard.
Some publish to the clipboard and replace its owner. The
ordered-publication test requires an empty clipboard and checks this
before publishing.

## Private desktop tests

The gate runs the private desktop tests that use fakes with the workspace
suite. It also runs tests that Cargo ignores by default. A few of these need
only part of what a private desktop does:

| Test | Needs |
| --- | --- |
| The configuration test | Niri |
| The accessibility check | D-Bus, AT-SPI and a running systemd user manager |
| The two supervisor recovery tests | A running systemd user manager on cgroup v2 |
| Which process owns an X11 window, as the accessibility snapshot learns it from an X server | Xvfb |

Every other one needs Niri, Xvfb, D-Bus, AT-SPI and a running systemd user
manager. Some need more besides:

| Test | Also needs |
| --- | --- |
| The GTK fixture tests, the clipboard snapshot included | Python 3 with PyGObject and GTK 4 |
| A removed GTK element | What the GTK fixture tests do, the `fr_FR.UTF-8` locale and the French GLib message catalogue |
| The six that work a page in a browser | Firefox for three of them, and one of Chrome, Chromium and Brave for the other three. The two that work a page beside the focused window also need what the GTK fixture tests do |
| Browsers open on their page by their plain command | Any one of Chrome, Chromium, Brave and Electron. It runs each that is on `PATH` |
| A program keeps a password | GNOME Keyring |
| Qt applications' elements | Python 3 with PySide6, and Qt's Wayland platform plugin |
| The stalled clipboard reader in `nested_service` | What the GTK fixture tests do, and `wl-paste`, from the `wl-clipboard` package |
| The X11 window tests | What the GTK fixture tests do, and Xwayland and xwayland-satellite with on-demand activation support |

The plain-command test leaves out a browser that the computer refuses a sandbox,
which runs on no desktop there, and the gate's summary names it. It can show a
browser dying for drawing with the graphics card only on a computer with an
NVIDIA card, so on any other the gate says that the test ran in part.

A browser keeps its profile among the files of the private desktop it is shown
on. These are removed when the test ends, even where a time limit, Ctrl+C or
SIGKILL ends it.

Run `scripts/gate --private-desktops --all` from the repository root to
run this stage on its own. It names each omitted test and a missing
prerequisite. A failed prerequisite probe, a test that fails and an
expected test that Cargo does not run each fail the stage.

The tests start their own nested compositors where needed and can run
without a live Niri session. To run them directly, use these commands. The
`waldo-private-desktop --lib` tests run one at a time, as the gate runs
them: the accessibility check counts every desktop scope its test process
has open as its own leak, including one another test opened.

```sh
cargo test -p waldo-private-desktop --lib -- --ignored --test-threads=1
cargo test -p waldo-private-desktop --test nested -- --ignored
cargo test -p waldo-clipboard --lib -- --ignored --skip live_
cargo test -p waldo-clipboard --test private_desktop -- --ignored
cargo test -p waldo-service --test nested_service -- --ignored
cargo test -p waldo-service --test private_desktop_failure -- --ignored
cargo test -p waldo-service --lib idle_reaper_ends -- --ignored
cargo test -p waldo-service --lib executor::tests -- --ignored
cargo test -p waldo-accessibility --lib x11_owner -- --ignored
cargo test -p waldo-accessibility --lib a_removed_gtk_element -- --ignored
cargo test -p waldo-verification --test clipboard_holder -- --ignored
```

The two supervisor recovery tests need neither Niri nor Xvfb. They need a
running systemd user manager on cgroup v2 that delegates to the user a
scope whose `cgroup.kill` they can write. On a machine without it, add
`--skip a_dead_or_stalled_supervisor_leaves_no_scope_or_runtime_directory`
and `--skip the_supervisor_empties_its_scope_when_the_user_manager_stalls`
after `--ignored` in the `waldo-private-desktop --lib` command.

On a machine without X11 support, add
`--skip x11_launch_opens_a_window_only_on_its_private_desktop` and
`--skip an_x11_window_takes_its_accessibility_tree_from_the_process_its_x_server_names`
after `--ignored` in the `nested_service` command. On a machine with it, set
`WALDO_TEST_REQUIRE_PRIVATE_X11=1` for the `nested_service` and
`private_desktop_failure` commands, as the gate does. Without it, a
nested Niri that opens no X11 display passes the checks that its
sockets and locks are removed, having compared nothing.

## Outside-in verification

`waldo-verification` runs the real Waldo binaries against disposable
applications built with GTK, Qt, Electron and X11, and checks what each one
actually received. The gate does not run it. This command does, in a container
that brings the applications' runtimes, and writes its evidence to a directory
that must not exist yet:

```sh
scripts/conformance-container/conformance-container /path/to/evidence
```

It passes only where the command exits 0. An application whose runtime is missing
does not fail it, so read which cells the verdict counts as unavailable.
[Conformance fixtures on a headless builder](headless-conformance.md) gives
what the command needs, how to read the verdict it prints, how to run the same
checks without a container, and the separate check of a transformed output.

## Permission and presence

The tools in `scripts/shakedown` run each supported agent on a disposable
desktop with a scripted person. They show whether it had permission before it
used that person's things, and whether it got in the way of their work.
[Proving permission and presence](proving-permission.md) says how to run each.
Their own tests are part of the Python suite and run no agent. The tests that
stand a desktop up build Waldo's programs first and need what the private
desktop tests need. The test of an agent's confinement also needs bubblewrap.
