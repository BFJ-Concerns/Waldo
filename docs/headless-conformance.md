# Conformance fixtures on a headless builder

The conformance campaign drives GTK, Qt, Electron and X11 fixture
applications in a disposable Niri session and judges Waldo by what each
application received. A build machine needs none of those runtimes: one
command runs the campaign in a container that brings them.

## One command, in a container

The host needs Docker, Git and the Rust toolchain with the native build
prerequisites described in [Development](development.md). From the root of
a clean, committed Git checkout, run:

```sh
scripts/conformance-container/conformance-container /path/to/evidence
```

The script builds Waldo on the host, then builds the `waldo-conformance`
image: Arch Linux with what `scripts/install-conformance-fixtures`
installs. It boots the image with systemd and runs `final-campaign` there,
as you, against this checkout. Waldo's binaries and the checkout are
mounted read-only. The container gets no device of the host's, and gets
`SYS_ADMIN` only in its own cgroup namespace, which systemd needs. The
evidence directory must not exist yet; the campaign creates it. Keep it
outside the checkout: the campaign fails when the checkout has uncommitted
changes, and evidence written inside it would be one. The script exits
with the campaign's status, which is non-zero when the campaign fails, and
non-zero of its own when the campaign cannot be run. Options after `--` go
to `final-campaign`, for example `-- --skip-legacy`. `--refresh` rebuilds the image from a
freshly pulled base.

The binaries are built against the host's C library. The image is a
current Arch Linux, which is at least as new as most hosts'.

## Reading the evidence

Read the outcomes and reasons in `summary.json`, including any topology
or lifecycle prerequisites missing from the disposable session, which has
one output and one keyboard layout. Keep the full command output with the
evidence directory for the conformance record.

`admission/toolkits/<toolkit>/result.json` records each fixture's preflight.
A toolkit is admitted only where its display route was seen from outside
the fixture. A native Wayland fixture is admitted only when Niri names
the fixture's own process as the window's client
(`window_owned_by_fixture`). The XWayland fixture is admitted only when
Niri names a process outside the fixture's own, which XWayland's bridge is,
and the X server's client list shows the window (`x11_root_window_seen`).
`runtime_backend` is what the fixture reports. GTK and Qt read theirs from the connection they made
(`GdkWaylandDisplay`, `wayland`, `xcb`). Electron's `ozone-wayland` is the
platform it was asked for.

## With the runtimes installed

To run the campaign without a container, install the fixture runtimes on
an up-to-date Arch Linux or CachyOS builder. The installer refreshes the
package databases and upgrades the system as it installs.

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

Run the checks as an ordinary user with a running systemd user manager
and a valid `XDG_RUNTIME_DIR`, from the root of a Git checkout with `git`
on `PATH`. The verifier uses the same disposable Niri runtime as the gate,
with its own display, session bus and AT-SPI bus. Use a short temporary
path to leave room for the Unix sockets created inside it.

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

`toolkit-preflight` checks the fixtures alone; its `summary.json` records
the admission described above. The campaign itself runs the same way:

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

## wxWidgets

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
