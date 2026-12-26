# Waldo

Waldo lets an agent observe and operate applications on a private desktop
or the operator's live Niri desktop. A local controller (`waldod`) serves a
private socket, and two bindings speak its versioned protocol — the `waldo` CLI for
full-fidelity reproduction and diagnostics, and `waldo-mcp`, the plugin's MCP
server, for the agent's normal loop. `README.md` and the guides under
`docs/` are the user documentation, kept truthful in the same change as any
behaviour they describe.

## The gate

`scripts/gate` checks formatting, runs `cargo check` and Clippy with
warnings denied, verifies the service file with `systemd-analyze --user`,
and runs the Cargo workspace, private desktop, live-session and Python
launcher tests. CI runs `scripts/gate --all` on every push and pull
request, including documentation changes. With `--all`, the gate
continues through later stages after a failure and names failed stages.
Its closing summary names each test it left out and why, and each browser that
a test left out. A full run fails where Cargo ignored a test that
`scripts/gate` neither runs nor lists as opt-in.
The hosted job has a 60-minute limit.

The gate runs from any shell and needs no Niri login. Its environment
decides where the live-session tests run.

- With `NIRI_SOCKET` and `WAYLAND_DISPLAY` both set, they run in that
  existing Niri session, the desktop the shell was opened on. A test that
  needs a controller starts its own on a private socket. The accessibility
  test also needs `DBUS_SESSION_BUS_ADDRESS`; where that is unset the gate
  omits the test and names the variable.
- With either unset, the gate starts a disposable Niri session on Xvfb,
  with a D-Bus session and an AT-SPI registry of its own, runs the live-session
  tests in it and ends it. This needs Niri, Xvfb, D-Bus, AT-SPI and a
  running systemd user manager.

The Python launcher suite uses the same environment as the live-session
tests when it is available. `scripts/run-python-tests.py` runs its tests several
at a time, each in a process of its own, so a test may not count on a fixed
path, port or display, or on the directory it is started in. One that runs
Waldo's programs gets them from `scripts/tests/built_programs.py`. If the
disposable session fails before the suite can run, `--all` records the failure
and tries the Python tests without Niri. The installer readiness test that
needs Niri is then skipped.

The private desktop tests use neither session: those that need a compositor
start nested ones of their own, and the gate names each test it omits and
the prerequisite that was missing. The Python tests that open a fixture
window give it a virtual X display of its own. `cargo test --workspace`
alone reports the live-session tests, the private desktop tests that need a
running desktop and the Qt fixture test as ignored.

The live clipboard tests stay outside the gate, whichever session it uses:
the `live_` unit tests of `waldo-clipboard`, its `live_session` test target,
and the `live_clipboard` test target of `waldo-service`. They need a live
Niri session whose clipboard is empty. Some replace the clipboard's owner.
The gate's clipboard tests use private desktops.
[Building and testing Waldo](docs/development.md) gives the commands for both sets.

For fast iteration between gate runs, `scripts/gate --check` runs every
stage but the tests and starts no session, `--private-desktops` and
`--session-tests` each run that part of the gate alone, and
`cargo check --workspace` alone is faster still.

Run `./install-local` only when a change is ready to replace your live
installation (a rehearsal with `WALDO_INSTALL_ROOT` leaves it alone): it
builds and installs the binaries, enables the user service, installs the
plugin, proves plugin loading and image delivery on a private desktop (with
no supported agent on `PATH`, it checks `waldo-mcp` there itself), and
records the live environment it found — outputs, scale, transforms, keyboard
layout, capabilities — as the installation's profile. It needs the active
Niri session. `./uninstall-local` takes an installation away again, and changes
with the installer: whatever one puts in place, the other removes or names. The
installer writes what it was given and where it put things to
`share/waldo/installation.json` beside the installed `bin`. The uninstaller and
the next upgrade read it, so that both go where Waldo is whatever the shell
has set, and so does each installed program, so that `waldo` in any shell
goes by the agents' configuration home and socket. `plugins/waldo/` is the
plugin source; never patch the installed copy. With the service running, `waldo --desktop live query` shows the
live desktop's profile, capabilities, outputs and keyboard layout.

## Architecture

- `waldo-protocol` owns the shared wire schema and action/result types. The
  doc comment on its `SCHEMA_MAJOR_VERSION` rules which changes take a new
  schema major and what moves with the number; additive result
  fields stay ignorable.
- `waldo-controller` owns sessions and the driving leases, one for each
  desktop. `waldo-service` connects that state machine to the desktops it
  serves — the live one and every private one, each with a set of backends
  of its own — and to batches, verification and the private controller
  socket. A request path takes the desktop its request resolved to and uses
  that desktop's backends only. Only the end of a lease restores a desktop's
  backends — held input released, virtual devices torn down, preserved state
  put back — and only through `Desktop::release_held_input`, which takes the
  `SessionCleanup` the controller granted for that lease; a connection that
  holds no lease is granted none. A test in `waldo-service` holds the
  sources to that one call.
- `waldo-cli` and `waldo-mcp` are bindings over the same controller protocol;
  `waldo-socket` supplies their transport.
- An agent needs the person's permission for their live desktop.
  `waldo-mcp`, which every agent comes through, refuses the request without a
  yes. Where the person has said in the conversation that the agent may, the
  agent reports that with the `permission` tool and nobody is asked. Agents
  read a yes into requests that hold none and into one that has ended, so a
  report quotes the person's words and says whether they give permission, only
  give work or no longer hold, and only the first is a yes. Keep it so that
  each of the three is as easy to send. Otherwise `waldo-mcp` has the client
  put the question and goes by its answer, and where the client cannot put it,
  the agent asks in its conversation. The
  question has no required field, and for the Codex CLI no field at all, because
  with approvals bypassed that is all it accepts by itself. How a person picks an
  always in the app's own prompt differs for each, and `Form` in `question.rs`
  says how. An always lasts until the person says that agents may no longer use
  the thing: telling an agent to stop ends a yes for once and leaves an always.
  An answer is
  recorded as its line is read, before the call that asked for it goes on, save
  a yes that comes after a Stop has withdrawn that call. The controller and the
  `waldo` CLI ask nothing. `waldo-settings` keeps the permissions given for
  good, in the installation's own configuration home. Nothing here defends
  against an agent that sets out to get round it.
- `waldo-settings` declares every runtime setting once — each value that
  differs between machines or people — while `install-local` reads its own
  installer settings from its environment. `docs/configuration.md`
  names every one of both kinds; a test enforces that.
- `waldo-action` grounds ordered actions. The Niri, screencopy, accessibility,
  clipboard, virtual-pointer and virtual-keyboard crates provide the desktop
  backends.
- `waldo-endpoints` names the sockets one desktop is reached through. A
  backend is built for the endpoints of the desktop it serves. The
  controller gets the live desktop's endpoints from its environment and
  obtains each private desktop's endpoints from its runtime. Its `deadline`
  module holds the wait on a descriptor that ends at a deadline, for the
  backends to share.
- `waldo-private-desktop` stands a private desktop up and ends it: its own
  compositor, display, session bus and runtime directory, and the
  environment that places a launched program on it.
- `waldo-verification` holds deterministic fixtures and outside-in evidence
  for the live contract.

## Cross-machine adaptability

Derive behaviour from runtime-discovered desktop state — output geometry,
scale, transforms, the compositor's keyboard layout, compositor capabilities,
application state — never from workstation-specific identifiers. Keep paths,
timings, applications and display layouts out of product logic. When a
genuine machine difference needs policy, expose it as a discovered capability
or as a setting declared in `waldo-settings` and documented in `docs/configuration.md`;
tuning internals (poll intervals, quiet periods, deadlines, resource caps)
stay internal.

## What agents read

Waldo tells an agent how to use it in four places, and says each thing in one of
them:

- `plugins/waldo/skills/desktop-control/SKILL.md`, the skill the plugin ships,
  says how to work with the tools: which desktop, permission, opening programs,
  staying out of the person's way, and finishing. It is one file. The MCP server
  serves it as a resource too, and a test fails on any other file beside it. The
  Antigravity CLI loads no more than 24,000 bytes of its body.
- The tools' descriptions, in `crates/waldo-mcp/src/guidance.rs`, say what each
  tool does and how its result reads. Claude Code gives the model no more than
  4,096 characters of one. The `permission` tool's is the whole of what counts as
  a yes.
- The doc comments on the request types, in `waldo-protocol` and in
  `act.rs` and `permission.rs` in `crates/waldo-mcp/src`, are the descriptions in
  the tools' input schemas. They explain single actions, fields and predicates.
  What only a reader of the code needs goes in a `//` comment there. The Codex CLI
  gives the model a schema whole only up to 5,000 bytes, and a test holds each
  tool's below that. `act` therefore takes a request of its own, in `act.rs`, that
  says in less room what the protocol's `ActRequest` does. Its comments say only
  what a value is, and the tool's description says what the actions do. An action
  added to the protocol is added there as well.
- A refusal, an error or a limitation says what to do next, where it is worded.

The server's instructions, in `guidance.rs` as well, are for a client with no
plugin. They repeat what a model must know before its first call, within 2,048
characters.

The text is short on purpose. A sentence earns its place where the code bears it
out and a capable agent could neither work it out nor see it in a schema or a
result. What an agent needs only when something happens is said by the result it
then gets. Text that is needed because a tool is awkward is a reason to mend the
tool. A sentence is not added or reworded because one agent went wrong.

The text changes with the runtime, in the same change, wherever that makes a
sentence untrue. A test in `guidance.rs` decodes every JSON example in it as a
request the tools take. `docs/usage.md` says what Waldo does, for a person looking
it up. `docs/agent-guidance.md` tells the reader whose agent can neither load a
skill nor read an MCP resource how to give it the skill. It names sections of
`SKILL.md`, and changes when one of those is renamed.

Defects in Waldo are reported on the public issue tracker named in the
README.
