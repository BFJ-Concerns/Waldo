---
description: Running the conformance campaign on a build machine, in one command through a container or with the toolkit runtimes installed
---

# Conformance fixtures on a headless builder

The conformance campaign drives GTK, Qt, Electron and X11 fixture
applications in a disposable Niri session and judges Waldo by what each
application received. A build machine needs none of those runtimes: one
command runs the campaign in a container that brings them.

## One command, in a container

The host needs Docker, Git, Python 3 and the Rust toolchain with the
native build prerequisites described in [Building and testing Waldo](development.md).
As the user who owns the checkout, not as root, run from the root of a
clean, committed Git checkout:

```sh
scripts/conformance-container/conformance-container /path/to/evidence
```

The script builds Waldo on the host, then builds the `waldo-conformance`
image: Arch Linux with what `scripts/install-conformance-fixtures`
installs. It boots the image with systemd and runs `final-campaign` there,
as you, against this checkout.

The checkout and Waldo's binaries are mounted read-only. For a linked
worktree, the script also mounts its Git directories outside the checkout
read-only, so the campaign can record the source commit. The only writable
host directory is a fresh staging directory beside the requested evidence
directory. When the campaign ends, the script moves the campaign's evidence
directory out of staging to the requested path, which is the one the
verdict names. The container gets no host devices. Its root gets
`SYS_ADMIN`, which systemd needs to manage the container's cgroups; that
also lets root in the container remount the checkout writable, so the
read-only mounts hold the campaign, which runs as you, and not the
image's own root processes: systemd and the Arch packages it starts.

The evidence directory must not exist yet; the campaign creates it. Keep
it outside the checkout: the campaign fails when the checkout has
uncommitted changes, and evidence written inside it would be one. The
script exits 0 only when `final-campaign` does, and non-zero when the
campaign fails or cannot be run. Options after `--` go to
`final-campaign`, for example `-- --seed 7`; `--skip-legacy` makes a
diagnostic run, which always exits non-zero. `--refresh` rebuilds the
image from a freshly pulled base.

The Arch Linux image must be able to run the host-built binaries. It needs
a compatible CPU architecture and ELF loader, and a C library that provides
the versions those binaries require.

## Reading the evidence

The verdict and the evidence use these names:

- A **cell** is one thing the campaign judges. It ends as passed, failed or
  unavailable. The verdict counts inconclusive cells too, but no check gives that
  result to a cell.
- **Admission**, or the preflight, is the check that a toolkit's fixture can run
  here and that its window can be seen from outside it. The campaign tries the
  toolkit only where it is admitted.
- A **toolkit journey** types text, presses keys, clicks, and changes workspace
  and window focus in one toolkit's fixture. There is one for each toolkit.
- The **legacy circuits** are three sets of checks on GTK fixtures:
  - the **coordinate circuits**, `legacy-coordinate-completion`, click a grid four
    ways: one that changes late, one that keeps changing after the click, one
    under an invisible widget that takes the click, and one where of two checks
    asked for with the click one holds and the other does not;
  - the **accessibility circuit**, `legacy-accessibility`, tries each
    accessibility action, and has one refused on an element that was replaced;
  - the **clipboard circuit**, `legacy-clipboard`, is
    [described below](#the-clipboard-circuit).
- The **coherent Act**, `coherent-act`, is one batch on the GTK fixture that
  drags, clicks, types, waits for a process to end and takes a picture.
- The **mixed-application task** goes through all four fixtures in one journey,
  [described below](#the-mixed-application-task).

The command ends with the campaign's verdict: whether it passed; a row
for each of GTK, Qt, Electron and XWayland, and one for the desktop's own
cells, counting the cells passed, failed, inconclusive and unavailable;
the mixed-application task by name; and every cell that did not pass,
with its reason. The legacy circuits and the coherent Act are counted
under GTK, whose fixture they run. Anything else that failed the
campaign, such as uncommitted changes in the checkout, is listed last.
An unavailable cell was not tried and does not fail the campaign, so a campaign
can pass on a machine that could run only one of the toolkits. Some cells are
always unavailable: those that need more than the disposable session's one
output and one keyboard layout, and those the campaign has no test for, such as
hot-plugging. `summary.json` holds the same outcomes in full, with the
evidence for each cell. Keep the command output with the evidence
directory for the conformance record. Each fixture's own diagnostics are
in the evidence, not the command output: the campaign's under
`fixture-output/`, the preflight's beside each toolkit's admission
result as `fixture-output.log`, and each legacy circuit's under `legacy/`,
also as `fixture-output.log`. Every fixture runs in English whatever the
session's language, since the circuits find some controls by the names a
toolkit gives them.

What a failed cell gives as its reason depends on how it failed:

| What happened | What the verdict shows |
| --- | --- |
| A journey or the coherent Act fell short | Everything it lacked, judged from the fixture's last state where an input it waited for never came |
| An Act stopped part-way | First its stop reason, the action that failed and why, then what was lacking. In the coherent Act, a wait that ran out is reported this way, beside the awaited process not being seen to end |
| Waldo refused an Act whole | The refusal alone, since there was nothing to judge |
| The accessibility or clipboard circuit could not go on | The error, and the checks that had failed before it |
| The first coordinate circuit, [the delayed change](#the-delayed-change), could not go on | That error, and the checks that had failed before it. The other three were not tried, and are not mentioned |
| A later coordinate circuit failed or could not go on | Every check that failed. A circuit that gave no result, or was not tried because of an earlier one, is `not judged` |

An error that ends the campaign before its verdict names the cells that had
failed by then.

An error, an Act that stopped part-way or a toolkit journey that fell short
sends Stop. Every clean-up step then runs, and one that also fails is reported by
its name, beside everything the checks found. Interrupting the verifier, or
sending it SIGTERM, asks its controller to end first, so that it releases held
keys and gives back a clipboard it holds, and then ends the fixtures. That can
take some 25 seconds. A campaign fails where its controller had to be killed,
crashed or exited with a failure. It still writes its summary, with the reason
under `controller_shutdown_error`.

Each toolkit journey types a private text. The saved request holds a label
in its place, and the campaign ends by looking for that text in everything
it kept. That search shows nothing unless a fixture received the text.
`private_marker_typed` in `summary.json` is true once a toolkit journey has put
the text in its fixture, whatever became of the journey after that. The
campaign fails where it is false.

The toolkit journeys check the entry's journal for the explicit F6 press
and release and Ctrl+F7 chord, including each transition, as the last keys
there. They follow the typed marker, since Waldo refuses text behind a key that
shows nothing. The marker has its own digest check. The surface journal must show three presses of
the primary button from the input Act, each released before the next. The
first must land where the relative pointer move ends, and a move past the
middle of the pointer path must follow the last release. The
journey then focuses another workspace on the same output and returns to
the fixture through a window focus Act. The workspace and window focus
records give Niri's focused ID before and after each Act and the target
ID. Each Act must have moved focus to its target, and the window must end
on the workspace it began on, with that workspace focused. A focus Act that
stopped part-way is reported, and Niri's focus is judged all the same.

The coherent Act checks where the pointer ended on the GTK surface after the
entry click. It also checks that the process named by its Wait was reaped
between dispatching the Act and receiving its reply. Failed toolkit,
mixed-application, coherent Act and legacy circuit cells link to the replies
they retained, including replies they could not use and the capability query
the coordinate circuits begin with.

### The delayed change

The coordinate circuit's first step clicks a grid that shows nothing of the
click and changes the colour of one cell two and a half seconds later. One
Act clicks, waits for `frame_changed` and captures. It passes only where the
wait reported a change and the returned picture shows it, and
`delayed_completion` in the circuit's `summary.json` records each part, and the
verdict names each that was missing. It is `failed` where the grid changed while
the Act ran and the wait or the picture missed it, and `inconclusive` where the
Act ended before the change or the grid was not seen to do its part. The circuit fails in both cases. A wait that times out returns no picture and is judged the
same way. Where the grid never changed at all, the circuit fails with that and
what became of the Act, and writes no `summary.json`.

### The clipboard circuit

The clipboard circuit replaces the session's clipboard and gives it back. A
separate process holds what was there from before the first change. It goes
on serving the clipboard after the verifier has exited, until something
else is copied, and gives it back by itself if the verifier is killed. A
clipboard that could not be given back fails the circuit, and so does any
other check its summary names. Each is reported, whichever others failed. A read
that gets no answer fails with its time limit instead of holding the
campaign. The cancelled paste counts only where the Stop came while it was
waiting. On a machine so busy that the paste ran out its own second first,
the check fails and says so.

### The mixed-application task

The mixed-application task is one journey on the campaign's live
desktop with the GTK, Qt, Electron and XWayland fixtures open together.
It drives the build's `waldo-mcp` through five steps:

1. An accessibility action: the GTK fixture's delayed-completion button
   is invoked through AT-SPI.
2. A visual action: the Qt fixture's entry is clicked at a place found in
   an observed frame, text is typed, then selected and copied with
   Ctrl+A and Ctrl+C.
3. A clipboard hand-off: the Electron fixture's entry, found the same
   way, is clicked and pasted into with Ctrl+V.
4. Induced staleness: the XWayland fixture's window is observed and then
   moved through Niri, and an Act citing that observation must be
   refused as `geometry_changed`, with no click, key or text reaching
   the fixture.
5. Re-observation: the moved window is observed again, and the same Act
   citing the new observation must type its text into the entry.

`mixed-application/task.json` records each step twice. The `dispatched`
record holds Waldo's refusal code, stop reason, receipts and application
outcome, with the action that failed and why under `failure`. The `completed` record holds what the fixture's own state
showed. An action step needs a successful Act with every receipt
executed and the intended effect seen by the fixture. The steps ask
Waldo to dispatch actions without verifying their effects, so the
expected application outcome is `inconclusive`. The staleness step
retains the XWayland fixture states from before and after the refusal.
Fixture states retain text digests. Act responses retain image digests
where the image data can be decoded.

A task that fails names every step that did not pass, and any error that
ended it or fixture that could not be ended.

The task is unavailable when any of the four fixtures was not admitted;
its reason names each fixture that could not run and why, and its
evidence points at their admission results. On a machine with only some
of the runtimes, the task is unavailable while the other toolkits' cells
still run. No agent takes part in it.

`admission/toolkits/<toolkit>/result.json` records each fixture's preflight.
A toolkit is admitted only where its display route was seen from outside
the fixture. A native Wayland fixture is admitted only when Niri names
the fixture's process or one of its descendants as the window's client
(`window_owned_by_fixture`). The XWayland fixture is admitted only when
Niri names a client outside that process tree and the X server shows the
window in its client list or root window tree (`x11_root_window_seen`).
The three legacy GTK circuits and the coherent Act use the GTK admission
result. Their cells are unavailable when that preflight cannot admit GTK.
`runtime_backend` is what the fixture reports. GTK and Qt read theirs from
the connection they made (`GdkWaylandDisplay`, `wayland`, `xcb`). Electron's
`ozone-wayland` is the platform it was asked for.

## With the runtimes installed

To run the campaign without a container, install the fixture runtimes on
an up-to-date Arch Linux or CachyOS builder. The installer refreshes the
package databases and upgrades the system as it installs.

```sh
sudo scripts/install-conformance-fixtures
```

On other distributions, install the equivalent runtimes. GTK uses Python
GObject, Pycairo and GTK 4. GTK is not admitted, and the reason names
Pycairo, where Python cannot load it. Qt uses PySide6 and the Qt 6 Wayland
and XCB platform plugins. Electron needs Wayland support and a working
Chromium sandbox. The X11 row uses Qt's XCB backend, XWayland,
xwayland-satellite with on-demand activation, and `xprop` and `xwininfo`
for independent window checks. The desktop uses Niri, Mesa, Xvfb, a D-Bus
session daemon and AT-SPI. The clipboard circuit uses `wl-copy` and
`wl-paste`. It checks for an empty selection using `wl-paste
--list-types`, which requests no clipboard payload. The transformed-output
check also uses wxPython, Pillow and Grim.

Run the checks as an ordinary user with a running systemd user manager
and a valid `XDG_RUNTIME_DIR`, from the root of a Git checkout with `git`
on `PATH`. The verifier uses the same disposable Niri runtime as the gate,
with its own display, session bus and AT-SPI bus. Use a short temporary
path to leave room for the Unix sockets created inside it. The controller's
socket goes under `TMPDIR`, or under `XDG_RUNTIME_DIR` where that path is
too long for a socket. With neither short enough, the campaign stops and
asks for a shorter `TMPDIR`. The verifier's MCP server is given that socket,
whatever `WALDO_SOCKET_PATH` your settings or environment name.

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
