---
description: Building Waldo, running the gate, the live, private desktop and outside-in tests, and a newcomer's walkthrough on a fresh machine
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
- live-session tests with available prerequisites
- private desktop tests with available prerequisites
- the Python tests under `scripts/tests`

`scripts/gate --check` runs every stage except the tests. CI runs
`scripts/gate --all`, which reports every failing stage instead of stopping
at the first.

The hosted gate installs Xvfb, xauth and GTK 4 with PyGObject for the
fixture window tests. It sets `WALDO_GATE_PYTHON` to the system interpreter
so the Python test suite can import the installed GTK bindings. The
Python test suite uses `python3` by default.

## Tests that need a live desktop

Cargo reports the live-session tests as ignored in the workspace suite.
The gate runs them in a separate stage. The Niri IPC round-trip test
needs only `NIRI_SOCKET`. The other tests also need `WAYLAND_DISPLAY`,
and the AT-SPI test needs `DBUS_SESSION_BUS_ADDRESS` as well. The gate
names each omitted test and its missing variables. Run the gate inside
a Niri session to exercise these tests, or run individual targets with
`--ignored` after Cargo's `--`.

Seven clipboard tests are ignored by default. Run them inside the Niri
session with an empty clipboard:

```sh
cargo test -p waldo-clipboard -- --ignored
cargo test -p waldo-service --test live_clipboard -- --ignored
```

These include reads against test owners that temporarily take the clipboard.
Some publish to the clipboard and replace its owner. The
ordered-publication test requires an empty clipboard and checks this
before publishing. One test launches a GTK fixture that needs Python 3
with PyGObject and GTK 4.

## Private desktop tests

The gate runs the private desktop tests that use fakes with the workspace
suite. It also runs tests that Cargo ignores by default. The configuration
test needs Niri. The accessibility check needs D-Bus, AT-SPI and a running
systemd user manager. The remaining tests need those services plus Niri and
Xvfb. The GTK fixture tests also need Python 3 with PyGObject and GTK 4.
The X11 window test needs Xwayland and xwayland-satellite with on-demand
activation support.

Run `scripts/gate --private-desktops --all` from the repository root to
run this stage on its own. It names each omitted test and a missing
prerequisite. A failed prerequisite probe, a test that fails and an
expected test that Cargo does not run each fail the stage.

The tests start their own nested compositors where needed and can run
without a live Niri session. To run them directly, use these commands.

```sh
cargo test -p waldo-private-desktop --lib -- --ignored
cargo test -p waldo-private-desktop --test nested -- --ignored
cargo test -p waldo-service --test nested_service -- --ignored
cargo test -p waldo-service --test private_desktop_failure -- --ignored
cargo test -p waldo-service --lib idle_reaper_ends -- --ignored
```

On a machine without X11 support, add
`--skip x11_launch_opens_a_window_only_on_its_private_desktop` after
`--ignored` in the `nested_service` command. On a machine with it, set
`WALDO_TEST_REQUIRE_PRIVATE_X11=1` for the `nested_service` and
`private_desktop_failure` commands, as the gate does. Without it, a
nested Niri that opens no X11 display passes the checks that its
sockets and locks are removed, having compared nothing.

These checks cover Niri configuration, the accessibility check, runtime
startup and cleanup, routing and overlapping batches through the daemon,
X11 launch isolation, Wayland launches without X11, idle expiry through the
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
clipboard circuit also needs wl-clipboard (`wl-copy` and `wl-paste`, with
`--watch` and `CLIPBOARD_STATE` support) and a POSIX shell (`sh`).
`scripts/verify-transformed-output.py` starts a disposable nested Niri to
check captures and pointer input on a transformed output.

## A newcomer's walkthrough on a fresh machine

`scripts/fresh-machine/fresh-machine` tries the README the way a newcomer
meets it: on a machine that has a Niri session, Claude Code and the
toolchain the README names, and nothing else of anyone's. It needs Docker
and `/dev/kvm`, and no graphical session, so it runs on a headless build
machine.

```sh
scripts/fresh-machine/fresh-machine build
scripts/fresh-machine/fresh-machine run --out RUN_DIR --prompt PROMPT_FILE \
    --claude-credentials ~/.claude/.credentials.json
```

`build` builds the image: an Arch Linux guest whose user, `user`, logs in on
the first console straight into a Niri session, with Claude Code installed
and not logged in, passwordless `sudo`, and Niri's default configuration.
The machine has no GPU, and Niri's console backend refuses a software
renderer, so the session's Niri runs as a window on a virtual X display,
as a private desktop's does, and its one output is Niri's 1280×800 `winit`
output. It writes the image to `~/.cache/waldo-fresh-machine`
(`--image` names another directory). Building again reuses Docker's cache;
`--refresh` takes current packages and Claude Code instead. Rebuilding
replaces the image, after which earlier runs' disks can no longer be read.

`run` starts a throwaway machine on a copy-on-write disk over the image, so
the image itself is never changed and every run starts from the same
machine. Once the Niri session is up, the machine runs one headless
`claude -p` turn in it with the prompt file's text, as from a terminal in
that session, then records its end state and powers off. The run stops the
machine after `--timeout` minutes (120 by default) if it has not stopped
itself.

The login is handed to the machine as it starts and is never part of the
image: `--claude-credentials` gives a Claude Code credentials file, and
`--env NAME` passes a variable such as `ANTHROPIC_API_KEY` from your
environment to the agent. Both are removed from the machine's disk once it
stops, whether it powered itself off or the run stopped it. Whatever the
agent printed of them stays in its transcript.

`--revision REV` serves that commit of your clone at the clone URL the
README gives, so a walkthrough can try a change before it is public. Git in
the machine is configured to rewrite that URL, which the agent can see.
The agent runs with `--dangerously-skip-permissions`; arguments after `--`
replace it.

Once the machine has stopped, `RUN_DIR` holds:

- `walkthrough/transcript.jsonl`: the agent's turn as stream JSON, and
  `agent-stderr.txt` and `agent-exit-status` beside it.
- `walkthrough/end-screen.png`, `end-windows.json` and `end-outputs.json`:
  the Niri session as the agent left it.
- `walkthrough/user-journal.txt`, `system-journal.txt` and
  `end-user-units.txt`: the machine's logs and the user's services.
- `console.log`: the machine's serial console, and `machine.json`: how and
  when it stopped.
- `end-state.qcow2`: the machine's disk. Where the machine powered itself
  off it holds only what the run changed and reads through the image;
  where the run stopped it, it is a whole copy of the disk.

Copy anything else out of the stopped machine with `read`, for example the
user's installed Waldo profile:

```sh
scripts/fresh-machine/fresh-machine read RUN_DIR /home/user/.local/state/waldo --to DEST
```
