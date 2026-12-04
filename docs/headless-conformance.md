# Conformance fixtures on a headless builder

Install the fixture runtimes on an up-to-date Arch Linux or CachyOS
builder. Run the checks as an ordinary user with a running systemd user
manager and a valid `XDG_RUNTIME_DIR`.

```sh
sudo scripts/install-conformance-fixtures
```

On other distributions, install the equivalent runtimes. GTK uses
Python GObject, Pycairo and GTK 4. Qt uses PySide6 and the Qt 6 Wayland and XCB
platform plugins. Electron needs Wayland support and a working Chromium
sandbox. The X11 row uses Qt's XCB
backend, XWayland, xwayland-satellite with on-demand activation, and
`xprop` and `xwininfo` for independent window checks. The desktop uses
Niri, Mesa, Xvfb, a D-Bus session daemon and AT-SPI. The clipboard circuit
uses `wl-copy` and `wl-paste`. The transformed-output check also uses
wxPython, Pillow and Grim.

## Toolkit fixture check

Build with the Rust toolchain and native build prerequisites described
in [Development](development.md). Run from the root of a Git checkout
with `git` on `PATH`. The verifier uses the same disposable Niri
runtime as the gate, with its own display, session bus and AT-SPI bus.
Use a short temporary path to leave room for the Unix sockets created
inside it. Keep `XDG_RUNTIME_DIR` set for the systemd user manager.

The examples use Arch's system Python and the default `electron` on
`PATH`. Both verifier commands accept `--python` for a different
interpreter and `--electron` for a different executable.

```sh
cargo build --locked -p waldo-private-desktop --example gate-session
cargo build --locked -p waldo-verification -p waldo-service -p waldo-mcp -p waldo-cli

run=$(mktemp -d /tmp/wf.XXXXXX)
export TMPDIR="$run"
target/debug/examples/gate-session "$run/desktop" \
    target/debug/waldo-verification toolkit-preflight "$run/preflight" \
    --fixture-directory crates/waldo-verification/fixtures \
    --python /usr/bin/python3
```

In `preflight/summary.json`, read the toolkit outcomes and any reasons
under `matrix_admission.cells`. The raw `toolkits` entries record
consumer readiness, event log validity and whether Niri found the
window. GTK and native Qt report `GdkWaylandDisplay` and `wayland`.
Electron's `ozone-wayland` label records the requested route. For
XWayland, check for `xcb` and confirm `x11_root_window_seen` separately
from the admission outcome.

## Outside-in campaign and wxWidgets

Use the same build to run the action campaign from a clean Git worktree.
Keep the full command output and the evidence directory for the conformance record. Review the
outcomes and reasons in `campaign/summary.json`, including any topology
or lifecycle prerequisites missing from the disposable session.

```sh
target/debug/examples/gate-session "$run/desktop" \
    target/debug/waldo-verification final-campaign "$run/campaign" \
    --waldod target/debug/waldod --mcp target/debug/waldo-mcp \
    --cli target/debug/waldo \
    --fixture-directory crates/waldo-verification/fixtures \
    --corpus-directory crates/waldo-verification/corpus/v5 \
    --plugin-manifest plugins/waldo/.claude-plugin/plugin.json \
    --python /usr/bin/python3
```

The wxWidgets fixture belongs to the separate transformed-output check.
The check starts its own Xvfb and Niri processes and requires the
nested output to report `Flipped180`. It compares full-output and
region captures against Grim and checks for button activation at the
centre. Put the Python with wxPython and Pillow first on `PATH` so
the driver and fixture use the same interpreter.

Capture the JSON record from stdout. The check removes its temporary
files, including the fixture event log, on exit.

```sh
python3 scripts/verify-transformed-output.py \
    --bin-dir target/debug --scratch-parent "$run" > "$run/wx-result.json"
```

Save any evidence you need before removing the run directory.
