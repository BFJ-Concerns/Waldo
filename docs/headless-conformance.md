# Conformance fixtures on a headless builder

Install the fixture runtimes on an up-to-date Arch Linux or CachyOS
builder. Run the checks as an ordinary user with a running systemd user
manager and a valid `XDG_RUNTIME_DIR`.

```sh
sudo scripts/install-conformance-fixtures
```

On other distributions, install the equivalent runtimes. GTK uses
Python GObject, Pycairo and GTK 4. Qt uses PySide6 and the Qt 6 Wayland and XCB
platform plugins. Electron needs an `electron` executable with Wayland
support and a working Chromium sandbox. The X11 row uses Qt's XCB
backend, XWayland, xwayland-satellite with on-demand activation, and
`xprop` and `xwininfo` for independent window checks. The desktop uses
Niri, Mesa, Xvfb, a D-Bus session daemon and AT-SPI. The clipboard circuit
uses `wl-copy` and `wl-paste`. The transformed-output check also uses
wxPython, Pillow and Grim.

## Toolkit fixture check

Build with the Rust toolchain and native build prerequisites described
in [Development](development.md). From the repository root, run the
verifier in the same disposable Niri runtime the gate uses. This gives
the fixtures their own display, session bus and AT-SPI bus.

```sh
cargo build --locked -p waldo-private-desktop --example gate-session
cargo build --locked -p waldo-verification -p waldo-service -p waldo-mcp -p waldo-cli

run=$(mktemp -d "$XDG_RUNTIME_DIR/wf.XXXXXX")
export TMPDIR="$run"
target/debug/examples/gate-session "$run/desktop" \
    target/debug/waldo-verification toolkit-preflight "$run/preflight" \
    --fixture-directory crates/waldo-verification/fixtures \
    --python /usr/bin/python3
```

Check `preflight/summary.json` for all four toolkit results. GTK, Qt and
Electron should report `GdkWaylandDisplay`, `wayland` and `ozone-wayland`
respectively. The XWayland row should report `xcb` and an X11 window seen.
Each row should have a ready consumer, a valid event log and a matching
Niri window. An unavailable row records its limitation in the summary.

## Outside-in campaign and wxWidgets

Use the same build to run the action campaign. Keep the full command
output and the evidence directory for the conformance record. Review the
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
Run it directly. It starts and ends its own Xvfb and Niri processes and
checks that the application's event log records activation at the button
centre.

```sh
/usr/bin/python3 scripts/verify-transformed-output.py \
    --bin-dir target/debug --scratch-parent "$run"
```

Save any evidence you need before removing the run directory.
