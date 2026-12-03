# Waldo

Waldo lets a Claude Code session observe and operate applications on a live
Niri Wayland desktop: a local controller (`waldod`) serves a private socket,
and two bindings speak its versioned protocol — the `waldo` CLI for
full-fidelity reproduction and diagnostics, and `waldo-mcp`, the plugin's MCP
server, for the agent's normal loop. `README.md` and the guides under
`docs/` are the user documentation, kept truthful in the same change as any
behaviour they describe.

## The gate

`scripts/gate` is the repository's quality gate: formatting, `cargo check`,
Clippy with warnings denied, `systemd-analyze --user verify` on the service
file, `cargo test --workspace`, and the Python launcher tests under
`scripts/tests`. CI runs it as `scripts/gate --all`, which runs every stage
and reports every failure rather than stopping at the first, on every push
and pull request, and every pull request — documentation included — is
expected to pass it. The guarded live-session tests return early, and count
as passed, when the session variables they check are missing —
`NIRI_SOCKET`, `WAYLAND_DISPLAY` or the D-Bus session bus, depending on the
test — so a run where those are missing, as on CI, does not exercise them;
run the gate inside the Niri session. Seven clipboard tests need the live
clipboard and are `#[ignore]`d instead of guarded, so they fail rather than
pass without the session; run them inside the session, with an empty
clipboard, using `cargo test --workspace -- --ignored`, since some publish
to the clipboard and replace its owner, while others read from test owners
that temporarily take the clipboard. One of them launches a GTK fixture
that needs Python 3 with PyGObject and GTK 4, and the ordered-publication
test returns early, and passes, unless the clipboard is empty. Live tests
never touch an installed service or its lease; those that need a controller
or a fixture window start their own, on private sockets and on the live
desktop. For fast iteration between gate runs, `scripts/gate --check` runs
every stage but the test suite, and `cargo check --workspace` alone is
faster still.

Run `./install-local` only when a change is ready to replace your live
installation (a rehearsal with `WALDO_INSTALL_ROOT` leaves it alone): it
builds and installs the binaries, enables the user service, installs the
plugin, proves plugin loading and image delivery, and records the environment
that proof exercised — outputs, scale, transforms, keyboard layout,
capabilities — as the installation's profile. It needs the active Niri
session. `plugins/waldo/` is the plugin source; never patch the installed
copy. With the service running, `waldo query` shows the current profile,
capabilities, outputs and keyboard layout through the controller.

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
- `waldo-settings` declares every runtime setting once — each value that
  differs between machines or people — while `install-local` reads its own
  installer settings from its environment. `docs/configuration.md`
  names every one of both kinds; a test enforces that.
- `waldo-action` grounds ordered actions. The Niri, screencopy, accessibility,
  clipboard, virtual-pointer and virtual-keyboard crates provide the desktop
  backends.
- `waldo-endpoints` names the sockets one desktop is reached through. A
  backend is built for the endpoints of the desktop it serves and never
  finds a desktop through the process environment, which names the live
  desktop alone; a test in that crate lists the sources that still do, and
  the service refuses to connect backends to any other desktop while that
  list is not empty.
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

`plugins/waldo/skills/desktop-control/SKILL.md` is the driving guidance the
plugin ships and the MCP server's instructions tell the model to load. Its
literal examples and stated facts change with the runtime, in the same
change: a new action variant, a changed result field, a new way to name a
desktop, a grounding rule learnt from an agent going wrong.
`docs/agent-guidance.md` gives the same facts to anyone adapting Waldo to
another agent and changes with them. The protocol tests decode every JSON
example in the skill through the protocol crate's wire types and require
every action, predicate and desktop selector variant to have one, so a
runtime change that outgrows the skill fails the gate until the skill
catches up.

Defects in Waldo are reported on the public issue tracker named in the
README.
