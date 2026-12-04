# Using Waldo

This page is the reference for Waldo's agent tools, its command-line
client and the results they return. The
[README](../README.md#usage) covers everyday use.

## MCP tools

| Tool | Request | Result |
| --- | --- | --- |
| `query` | `include_windows`, optional `desktop` | One desktop's outputs, workspaces, focus, keyboard layout and lease state, with capabilities and the list of every desktop the controller serves |
| `observe` | `source`, `include_accessibility`, optional `continue_from` and `desktop` | An observation identifier, coordinates, a PNG and any available accessibility state; `accessibility_limitation` says why requested accessibility state is missing |
| `act` | `observation_id`, ordered `actions`, `verification` predicates | Per-action receipts, the application outcome and, when available, a resulting observation. Verification is judged on that resulting observation, so a predicate it cannot measure — an element predicate without accessibility, a frame comparison against another source — is refused before any action |
| `stop` | Empty object | Cancels the client's batch and releases its driving lease and any held input on every desktop it drives, and touches no desktop the client does not drive; `released_sessions` lists each driving session it ended with its `desktop_id`, and `cleanup_limitation` says what cleanup could not restore, such as a preserved clipboard |

A tool result carries `isError` when the controller refuses the request,
an `act` batch fails to complete, cleanup leaves desktop state unrestored,
or an observation image fails to render. The result retains any action
receipts and `cleanup_limitation`. When presentation fails,
`presentation_error` gives the reason and the result omits the image.
A completed batch with an inconclusive application outcome is successful.

`desktop` names the desktop a Query or an Observe is about:
`{"type":"live"}` for the live desktop, `{"type":"private"}` for the caller's
own private desktop, which the first request that names it starts, or
`{"type":"existing","desktop_id":N}` for one that Query listed. A request
that names none is about the caller's own private desktop, as
`{"type":"private"}` is, so a session works on a private desktop of its own
unless it asks for the live one. An `act` names no desktop: it runs on the
desktop its observation was taken on.

An observation source is a whole output, a window, or a region of an output.
Actions are tagged by `type`, for example:

```json
{"type":"pointer_click","position":{"x":226,"y":156},"button":"primary","count":1}
```

MCP `tools/list` gives each tool's input schema. `waldo schema` prints the
complete versioned protocol schema without connecting to a controller, and is
the authority on every action and predicate variant.

## Command-line client

`waldo` speaks the same protocol as the MCP server, with subcommands `schema`,
`query`, `observe`, `act`, `send`, `desktops`, `end-desktop`, `screenshot`
and `launch`; run `waldo <command> --help` for a command's options. Each but
`launch` prints the controller's JSON response and exits with
status 1 when the controller refuses the request, a batch fails to
complete, a reply carries a `cleanup_limitation`, or any part of a composed
result fails. The expected cancellation from `--stop-after-ms` succeeds
when Stop succeeds and there is no `completion_error`. `waldod` serves
`$XDG_RUNTIME_DIR/waldo/controller.sock` unless the `WALDO_SOCKET_PATH`
setting names another socket, and both `waldod` and `waldo` accept
`--socket PATH`.

Each `waldo` invocation is a controller connection of its own, so a Query,
Observe or Act grounding names its desktop in its document or with
`--desktop`: `live`, `private`, or a desktop identifier. There is no
default: a request naming neither is refused and nothing is sent, because
the controller would take it as that invocation's own private desktop and
leave one behind unasked. `--desktop private` stands up a private desktop
for the invocation, which stays after it exits and is listed by
`waldo desktops`; pass its identifier as `--desktop N` to keep later
invocations on it.

An observation and its identifier belong to the controller connection that
requested it, so separate `waldo` invocations do not share one. `waldo act`
therefore takes an observe document as well as the act document: it captures
fresh grounding on its own connection and substitutes that observation's
identifier before dispatch. With `observe.json` containing:

```json
{"source":{"type":"output","output_id":"OUTPUT_NAME"},"include_accessibility":false}
```

where `OUTPUT_NAME` is an output identifier from `waldo --desktop live query`, and `act.json`
holding `observation_id`, `actions` and `verification`, run:

```sh
waldo --desktop live act act.json --observe observe.json
```

The driving lease belongs to the connection that acquired it, so stopping
or handing it over happens within the same invocation: `waldo act
--stop-after-ms MS` cancels the batch through Stop after a delay, and
`--handover-to CONNECTION` transfers the lease once the batch completes.
Handover is available through the CLI only; MCP clients finish their driving
session with Stop.

`waldo launch DESKTOP_ID -- COMMAND [ARGUMENT...]` runs a program on a
private desktop, named by the identifier Query lists it under. The `waldo`
process becomes the program, in the environment that places it on that
desktop and gives it no route to another, so the process identifier, exit
status and output are the program's own, and the controller records the
process as launched there. When the controller refuses, nothing is run: the
refusal is printed and the exit status is 1. A program for the live desktop
is started from the shell as usual.

`waldo desktops` lists the private desktops, each with the connection it was
stood up for (`owner`, which may since have disconnected) and the session and
connection driving it, if any. The list is available on a headless machine.
`waldo end-desktop DESKTOP_ID` ends one, with every application launched in
it, whoever drives it. The desktop leaves the list when its ending
begins. A repeated command for that ID returns `unknown_desktop`, even
while cleanup is still in progress.
`waldo screenshot DESKTOP_ID PATH` captures the desktop's focused output, or
`--output OUTPUT_ID`, and writes it to `PATH` as a PNG readable by its owner
alone; it prints the desktop, output and path, or the controller's refusal,
in which case nothing is written.

## Image coordinates and results

Full-output, region and supported foreground-window captures are oriented to
the logical desktop. Buffer row inversion and output rotation or reflection
are applied before PNG encoding. `coordinates.transform` describes the output;
it has already been accounted for in the image.

`source_pixels` gives the desktop-oriented capture dimensions.
`model_image_pixels` gives the delivered image dimensions. MCP preserves aspect
ratio and limits the longest image edge to `WALDO_MODEL_IMAGE_MAX_EDGE`
(default 2048 pixels), leaving smaller images unscaled; the CLI returns the
controller image without that presentation resize. An image point maps into
`logical_bounds` as follows:

```text
logical_x = origin.x + image_x * width / model_image_pixels.width
logical_y = origin.y + image_y * height / model_image_pixels.height
```

Positions in actions are desktop-logical coordinates; output and window
identifiers come from Query. MCP returns the PNG as an image content block and
marks it `delivered_as_content` in the structured observation.
Geometry-dependent actions cite the observation used for their coordinates,
and `continue_from` must name an observation of exactly the same source.
Changed output layout, geometry or relevant focus can make that grounding
stale.

An `executed` receipt confirms dispatch, not application completion.
`application_outcome` and `completion_evidence` report what post-action evidence
supports; an inconclusive result can accompany a dispatched action. Batches
stop at a failed or unverifiable execution boundary and do not roll back
earlier actions. An indeterminate receipt means an action may have executed.

## Schema majors

The controller and every client name the protocol's schema major when they
connect, and `waldo schema` prints it as `schema_major`. The controller
serves only a client that names its own major; any other gets an
`incompatible_schema` error that gives both numbers. `./install-local`
installs both ends together, so that error means one of them is still
running from an earlier build: start a new agent session, so that it
launches the installed MCP server, or restart the controller with
`systemctl --user restart waldod`.

A request document you kept under an earlier major may need changing before
the CLI replays it as it first ran. Each major says here what it changed and
what to do:

- **Major 3** names desktops on the wire. Observe and Query results say
  which desktop they describe, Query lists every desktop the controller
  serves, and Observe, Query and Handover requests can name one. EndDesktop
  and PrepareLaunch also name a desktop. Observe and Query that name no
  desktop select the caller's own private desktop, and the CLI refuses to
  send one without `--desktop`. A request document kept under major 2 was
  about the live desktop: add `"desktop":{"type":"live"}` to an Observe or
  Query document, or give `--desktop live`, to replay it there.

## Scope and limits

Waldo drives the Niri session its environment names: the compositor reached
through `NIRI_SOCKET` and `WAYLAND_DISPLAY`, and the controller socket under
`XDG_RUNTIME_DIR`. Query reports which backends are available and, for each
unavailable one, its `limitation`.

- A private desktop runs Niri on an off-screen Xvfb display, with its own
  Wayland output, input seat, D-Bus session bus and accessibility bus. It
  requires Niri, Xvfb, Python 3, D-Bus with the AT-SPI bus service installed, and a
  running systemd user manager to contain the desktop's processes. Query's
  `private_desktop` capability reports missing executables, an unreachable
  user manager or an AT-SPI registry that fails to answer on a private bus.
  The controller checks the AT-SPI registry when it starts and keeps the
  answer, checking again in the background once the answer is a minute old
  and whenever a private desktop starts, so installing or removing the
  service shows in Query within about a minute.
  Applications launched through Waldo use a disposable home directory for
  their profiles, which is removed when the desktop ends.
- Query's `capabilities.x11` describes the desktop queried. Private
  desktops use Niri's XWayland integration, which needs Xwayland and
  xwayland-satellite with on-demand activation support. When X11 is available,
  `waldo launch` gives applications that desktop's X display. Otherwise
  Query explains the limitation and Wayland launches still work.
- By default, a private desktop's two-hour idle timeout starts after its last
  request or batch finishes. Stop releases the driving lease and leaves the desktop
  open. The controller checks for stopped compositors about every half
  minute and begins closing their desktops, cancelling any active batch.
  Until closing begins, the owner's requests for `private` can return retryable
  `unknown_desktop`. Once closing begins, the owner's next request for
  `private` starts a replacement, even while the old desktop's
  applications and their child processes are still shutting down. If the
  controller exits abruptly, a separate supervisor closes the desktop
  and removes its runtime directory.
- On each desktop, operation is foreground-only and single-driver. One
  connection holds a desktop's driving lease, and pointer, keyboard and
  clipboard input land on that desktop's foreground; only window and
  workspace operations can target an unfocused window by its ID. Background
  application input and an independent seat on the live desktop are not
  supported.
- Niri is the only supported compositor, and Claude Code the only fully
  supported agent.
- Waldo is a supervised development tool for your own machine. It is not fit
  for unattended operation or a shared workstation, and no packaged releases
  exist.
