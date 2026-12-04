---
description: Building Waldo, running the gate, and the live, private desktop and outside-in tests
---

# Development

[`AGENTS.md`](../AGENTS.md) describes the crate layout and the conventions
contributors follow.

## Building

```sh
cargo build --workspace
```

This needs Rust 1.88 or later and the libxkbcommon development headers.

## The gate

`scripts/gate` runs locally and in CI on every push and pull request. Its stages are

- `cargo fmt --check`
- `cargo check`
- Clippy with warnings denied
- `systemd-analyze --user verify` on the service file
- `cargo test --workspace`
- private desktop tests with available prerequisites
- live-session tests on Niri
- the Python tests under `scripts/tests`

`scripts/gate --check` runs every stage except the tests. CI runs
`scripts/gate --all`, which continues through stages after a failure and
names failed stages. Individual ignored test invocations have five minutes,
including any compilation. The Python suite has ten minutes and the
disposable session stage has twenty minutes. The hosted job has a
60-minute limit, including provisioning.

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

The hosted gate provisions these prerequisites plus Xwayland,
xwayland-satellite, xauth and GTK 4 with PyGObject. It uses the system
interpreter via `WALDO_GATE_PYTHON`. The Python suite defaults to
`python3` and names each skipped fixture window test and its missing
prerequisite. CI sets `WALDO_GATE_REQUIRE_FIXTURE_WINDOWS=1` and
`WALDO_GATE_REQUIRE_PRIVATE_DESKTOPS=1` so missing fixture window or
private desktop prerequisites fail the gate.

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
suite. It also runs tests that Cargo ignores by default. The configuration
test needs Niri. The accessibility check needs D-Bus, AT-SPI and a running
systemd user manager. The remaining tests need those services plus Niri and
Xvfb. The GTK fixture tests, including the clipboard snapshot, also need
Python 3 with PyGObject and GTK 4.
The X11 window tests need Xwayland and xwayland-satellite with on-demand
activation support. The test of how the accessibility snapshot learns from
an X server which process owns an X11 window needs only Xvfb.

Run `scripts/gate --private-desktops --all` from the repository root to
run this stage on its own. It names each omitted test and a missing
prerequisite. A failed prerequisite probe, a test that fails and an
expected test that Cargo does not run each fail the stage.

The tests start their own nested compositors where needed and can run
without a live Niri session. To run them directly, use these commands.

```sh
cargo test -p waldo-private-desktop --lib -- --ignored
cargo test -p waldo-private-desktop --test nested -- --ignored
cargo test -p waldo-clipboard --lib snapshot_reads_a_gtk_offer -- --ignored
cargo test -p waldo-clipboard --test private_desktop -- --ignored
cargo test -p waldo-service --test nested_service -- --ignored
cargo test -p waldo-service --test private_desktop_failure -- --ignored
cargo test -p waldo-service --lib idle_reaper_ends -- --ignored
cargo test -p waldo-accessibility --lib x11_owner -- --ignored
```

On a machine without X11 support, add
`--skip x11_launch_opens_a_window_only_on_its_private_desktop` and
`--skip an_x11_window_takes_its_accessibility_tree_from_the_process_its_x_server_names`
after `--ignored` in the `nested_service` command. On a machine with it, set
`WALDO_TEST_REQUIRE_PRIVATE_X11=1` for the `nested_service` and
`private_desktop_failure` commands, as the gate does. Without it, a
nested Niri that opens no X11 display passes the checks that its
sockets and locks are removed, having compared nothing.

These checks cover Niri configuration, the accessibility check, the X
server's record of which process owns an X11 window, runtime
startup and cleanup, routing and overlapping batches through the daemon,
X11 launch isolation, the accessibility tree of an X11 window shown
through Niri's X11 bridge, clipboard paste while a watcher reads every offer,
Wayland launches without X11, idle expiry through the
daemon argument, and the end of a desktop whose compositor died. On hosts
where nested Niri serves X11, the compositor-death test checks that both a
crashed desktop and its explicitly closed replacement release their X11
sockets and locks, and the three-desktop test checks the same of the
desktops whose controller it kills, one of them with an X11 client
connected.

## Outside-in verification

`waldo-verification` runs the real Waldo binaries against disposable
application fixtures and checks what each application actually received.
Its fixtures need GTK 4, Qt through PySide6, wxPython and Electron; the
clipboard circuit also needs wl-clipboard (`wl-copy` and `wl-paste`).
`scripts/verify-transformed-output.py` starts a disposable nested Niri to
check captures and pointer input on a transformed output.
