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
Its closing summary names each test it left out and why, and a full run
fails where Cargo ignored a test that `scripts/gate` neither runs nor lists
as opt-in.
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
tests when it is available. If the disposable session fails before the
suite can run, `--all` records the failure and tries the Python tests
without Niri. The installer readiness test that needs Niri is then
skipped.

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
  with approvals bypassed that is all it accepts by itself. An answer is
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

## The desktop-control skill

`plugins/waldo/skills/desktop-control/` is the driving guidance the plugin
ships and the MCP server's instructions tell the model to load. The skill is
that whole directory, in two kinds of file:

- `SKILL.md` is the body an agent loads whole, and holds what bears on every
  session: the two desktops, untrusted content, the control loop, the
  everyday action shapes, what an Act's outcome means, the grounding rules,
  and how a program is launched, owned and cleaned up.
  Keep the text after its front matter within 20,000 bytes. The Antigravity
  CLI loads no more of a skill's body than 24,000, and the room between lets
  a fact be added without the body being rearranged to fit it.
- `references/<subject>.md` holds what an agent needs only at one moment: a
  refusal to recover from, a rarer action, a kind of program. The body names
  the file where the agent needs it, in backticks, by its path from the
  skill's directory (`references/action-shapes.md`), and says when to read
  it. The body keeps the rule an agent would otherwise break without
  noticing, and the file carries the rest.

New guidance goes in a reference file unless every session needs it, and a
fact is stated in one file only. `docs/usage.md` says what Waldo does, for a
person looking it up; what an agent is to do is said in the skill and on no
page. `docs/agent-guidance.md` tells the reader whose agent can neither load a
skill nor read an MCP resource how to give it the skill's files. It names
sections of `SKILL.md`, and changes when one of those is renamed. A file
refers to another by the same path from the skill's directory, wherever the
reference is written, since that path is also what resolves against the
skill's URI when the skill is read as an MCP resource. The MCP server serves
each file from a table in `crates/waldo-mcp/src/guidance.rs`, and its tests
fail until a file added to or removed from the skill's directory is added to
or removed from that table.

The skill's literal examples and stated facts change with the runtime, in the
same change: a new action variant, a changed result field, a new way to name a
desktop, a grounding rule learnt from an agent going wrong. The protocol tests
decode every JSON example in the skill's directory through the protocol
crate's wire types and require every action, predicate and desktop selector
variant to have one, so a runtime change that outgrows the skill fails the
gate until the skill catches up.

Defects in Waldo are reported on the public issue tracker named in the
README.
