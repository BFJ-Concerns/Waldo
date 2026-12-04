---
description: What ./install-local does, how it proves the installation, rehearsal installs and Codex
---

# Installing Waldo

Run `./install-local` from a terminal inside your Niri session; the
[README](../README.md#requirements) lists what it needs.

Before you run it, clear anything sensitive from your screen. The
installer's proof turn sends a screenshot of one of your live outputs to
Claude, and where Codex is installed, its proof turn sends one to OpenAI.

The installer:

1. builds and installs `waldod`, `waldo` and `waldo-mcp` with `cargo install`
   (into `~/.cargo/bin` by default);
2. installs and starts the `waldod` user service;
3. copies the plugin to `~/.local/share/waldo/plugins/waldo` and registers it
   with Claude Code through a directory marketplace there;
4. proves the installation with one real headless Claude Code turn; and
5. records what it found — outputs, scale, transforms, keyboard layout and
   capabilities — in
   `${XDG_STATE_HOME:-$HOME/.local/state}/waldo/environment.json`.

A failed required metadata probe stops the install and records the
installation as unavailable. An available profile requires the binary
checksum, Claude Code version and source revision and working-tree status
to have been obtained successfully.

The proof turn runs Claude Code from an empty private directory with its
built-in tools removed, Waldo's read-only `query` and `observe` tools
pre-approved and permission prompts turned off, so any other tool call is
denied unless your own Claude Code settings (permission rules, hooks or
permission mode) allow it. The turn is asked to Query and then Observe
your live desktop, naming it in both requests: that is the desktop whose
outputs and capabilities the installer records, and a request naming no
desktop would start a private desktop instead. It passes only when the
transcript shows the candidate plugin loaded from the marketplace, its
reported version and manifest and skill bytes match the candidate, its MCP
server connected, and exactly one Observe call, whose result carries an
image of the live desktop, with no Act or Stop call. The model's reply
supplies a completion marker. The installer requires the transcript proof
before it records the installation as available.

The installed plugin starts `waldo-mcp` by its absolute path, so agent
sessions need no extra `PATH` setup. To check the controller afterwards with
the command-line client, which lives in Cargo's bin directory (`~/.cargo/bin`
unless you configured another; add it to your `PATH` or use the full path):

```sh
waldo --desktop live query --include-windows
```

Run `./install-local` again to upgrade after pulling new changes. An existing
Claude Code marketplace manifest must be readable JSON or the install stops
with a diagnostic; an unreadable Codex manifest fails only the best-effort
Codex registration. Marketplace updates preserve other plugins' entries and replace
the manifest atomically.

## Rehearsal installs

Set `WALDO_INSTALL_ROOT` to a disposable directory to rehearse an installation
without touching your real one. A rehearsal installs into that tree, uses its
own controller socket, leaves the canonical service and your Claude Code
configuration alone, loads the candidate plugin for the proof turn only (with
`claude --plugin-dir`), and removes its temporary controller on exit. The
private socket is used only when `WALDO_SOCKET_PATH` is not already set: a
value inherited from your environment is used as given, so unset it first if
it names your live controller's socket.

Existing runtime and socket-parent directories that are separate from the
binary and plugin installation destinations keep their permissions. They
must belong to your user and have mode 0700; unsuitable ones are refused
before the service file is written. A directory shared with a binary
installation destination is made private by the binary installation stage,
so keep these paths separate. Cleanup removes only directories the
rehearsal created.

## Codex

Codex support is best-effort. When `codex` is on `PATH`, the installer also
registers the plugin in Codex's marketplace and proves it with its own turn,
given the same request as Claude Code's: `codex exec` in a read-only sandbox
must make exactly one Observe call, whose result carries an image of the
live desktop, and no Act or Stop call. The installed plugin must have the
candidate's exact version and matching plugin and MCP manifest bytes. A Codex failure is reported and
recorded under `installation.agents.codex` in the environment file but never fails the
installation; when Codex is absent, it is recorded as `{"present": false}`. A
rehearsal links your existing Codex login into a private Codex home. A relative
`WALDO_CODEX_AUTH_SOURCE` is resolved from the installer's invocation directory
to an absolute path before linking.

The installer's own settings are listed under
[Installer settings](configuration.md#installer-settings).
