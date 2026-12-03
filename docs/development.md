# Development

[`AGENTS.md`](../AGENTS.md) describes the crate layout and the conventions
contributors follow.

## Building

```sh
cargo build --workspace
```

This needs Rust 1.88 or later and the libxkbcommon development headers.

## The gate

`scripts/gate` runs the checks CI runs on every push and pull request:

- `cargo fmt --check`
- `cargo check`
- Clippy with warnings denied
- `systemd-analyze --user verify` on the service file
- `cargo test --workspace`
- the Python tests under `scripts/tests`

`scripts/gate --check` runs every stage except the tests. CI runs
`scripts/gate --all`, which reports every failing stage instead of stopping
at the first.

## Tests that need a live desktop

Most tests that need a live desktop check for the session variables they use
— `NIRI_SOCKET`, `WAYLAND_DISPLAY` or the D-Bus session bus — and return
early, counting as passed, when those are missing. A run without them, such
as CI's, has not exercised those tests, so run the gate inside a Niri
session.

Seven clipboard tests are ignored by default. Run them inside the Niri
session with an empty clipboard:

```sh
cargo test -p waldo-clipboard -- --ignored
cargo test -p waldo-service --test live_clipboard -- --ignored
```

These include reads against test owners that temporarily take the clipboard.
Some publish to the clipboard and replace its owner. The
ordered-publication test returns early, and passes, unless the clipboard is
empty, and one launches a GTK fixture that needs Python 3 with PyGObject and
GTK 4.

## Private desktop tests

The gate runs the private desktop tests that use fakes. Seven tests that
start real desktop processes are ignored by default. To run them, have
Niri, Xvfb, D-Bus and AT-SPI installed, with a running systemd user
manager. The application
fixtures need Python 3 with PyGObject and GTK 4. Use the following commands
from the repository root. The tests start their own nested compositors
where needed and can run without a live Niri session.

```sh
cargo test -p waldo-private-desktop --lib -- --ignored
cargo test -p waldo-private-desktop --test nested -- --ignored
cargo test -p waldo-service --test nested_service -- --ignored
cargo test -p waldo-service --test private_desktop_failure -- --ignored
cargo test -p waldo-service --lib idle_reaper_ends -- --ignored
```

These checks cover Niri configuration, the accessibility check, runtime
startup and cleanup, routing and overlapping batches through the daemon,
idle expiry, and the end of a desktop whose compositor died.

## Outside-in verification

`waldo-verification` runs the real Waldo binaries against disposable
application fixtures and checks what each application actually received.
Its fixtures need GTK 4, Qt through PySide6, wxPython and Electron; the
clipboard circuit also needs wl-clipboard (`wl-copy` and `wl-paste`, with
`--watch` and `CLIPBOARD_STATE` support) and a POSIX shell (`sh`).
`scripts/verify-transformed-output.py` starts a disposable nested Niri to
check captures and pointer input on a transformed output.
