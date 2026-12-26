---
description: Every runtime and installer setting, with its default and effect, and how the keyboard layout is found
---

# Configuration

This page lists the settings Waldo's programs read at run time, how the
keyboard layout is found, and the settings `./install-local` reads.

## Runtime settings

Waldo's binaries read their settings from
`${XDG_CONFIG_HOME:-$HOME/.config}/waldo/settings`, one `NAME=VALUE` per line:

```sh
# Paste with Ctrl+Shift+V, as terminals expect
WALDO_CLIPBOARD_PASTE_CHORD=ctrl+shift+v
```

Installed programs use the configuration home the installer was run with,
whatever `XDG_CONFIG_HOME` says where they are started
([Checking the installation](installation.md#checking-the-installation)). A
build you run without installing it goes by its own environment. As the XDG base
directory specification requires, a relative or empty `XDG_CONFIG_HOME` is then
ignored, and when neither it nor `HOME` is an absolute path, no settings file is
read.

Blank lines and lines starting with `#` are ignored, values are not quoted,
and a name that is not a setting is an error. A setting can also come from
the process environment, and some have a command-line flag; the flag wins,
then the environment, then a value the installer was run with, then the
settings file, then the default. Every Waldo binary reads the file whenever it
resolves a setting, however it was launched. Restart `waldod` after changing a value it reads.

| Setting | Default | Effect |
| --- | --- | --- |
| `WALDO_SOCKET_PATH` | `$XDG_RUNTIME_DIR/waldo/controller.sock` | The private controller socket `waldod` serves and both clients connect to. An absolute path; a relative one is refused, and a relative `XDG_RUNTIME_DIR` counts as unset. The directory that holds the socket must belong to you, be closed to everyone else (mode 0700) and not be a symbolic link, or `waldod` does not start; one that does not exist is made so. After changing the path, restart `waldod` and quit each app you use an agent in, since a running MCP server keeps the path it started with. |
| `WALDO_LEASE_IDLE_TIMEOUT_SECONDS` | `30` | How many seconds an agent may be idle on a desktop before Waldo lets go of the keys and buttons it holds there and another agent can take over. [The driving lease](usage.md#the-driving-lease) says what counts as idle. A whole number of seconds, at least 1. |
| `WALDO_CLIPBOARD_PASTE_CHORD` | `ctrl+v` | Clipboard-paste key names separated by `+`; whitespace around each name is trimmed and empty names are refused at start-up. Key names use the virtual keyboard vocabulary and are checked against the active layout at paste time; an unavailable key fails without a default-chord fallback. |
| `WALDO_MODEL_IMAGE_MAX_EDGE` | unset | Longest edge in pixels that a whole MCP picture may have. A positive whole number; smaller pictures are delivered unscaled. Unset, a picture goes as one image of at most 2,000 pixels on its longest edge, and somewhat less where it is nearly square, or, where `WALDO_MODEL_IMAGE_MAX_BYTES` is set, in parts at up to full size ([Image coordinates and results](usage.md#image-coordinates-and-results)). Set over 2,000, it is the only limit on a picture sent as one image, for a client that takes a larger one. Lower it to spend fewer tokens on pictures. Restart the MCP process after changing it. |
| `WALDO_MODEL_IMAGE_FORMAT` | `webp` | Format of MCP images: `webp`, or `png` for a client or model that cannot read WebP. PNGs are usually larger. Restart the MCP process after changing it. |
| `WALDO_MODEL_IMAGE_MAX_BYTES` | unset | The most bytes of an image that your client shows its model. An MCP picture then goes in up to nine parts, each within this size and 2,000 pixels on an edge, at the largest size Waldo finds that they can hold, up to full size. A picture they cannot hold at half its size is sent whole ([Image coordinates and results](usage.md#image-coordinates-and-results)). A positive whole number; unset, pictures are never cut. The Antigravity CLI plugin sets it to `10240` in the server's environment, which wins over the settings file. Restart the MCP process after changing it. |

## What agents may use without asking

Beside the settings file, `waldo/permissions` holds what you have allowed
agents for good: a file named `live-desktop` for your desktop, and one named
`accounts` for using your saved passwords, signing in as you, opening
programs with your own profile and using accounts of yours already signed in on
a private desktop. What is already signed in on your desktop comes
under `live-desktop`.
Neither is there until you say yes for good. The file being there is the
permission, and deleting it takes the permission back. `waldo permission`
shows and changes both. [Giving an agent permission](permission.md) says what
each covers.

## Keyboard layout

Keyboard input uses the keymap the compositor reports, so the layout needs
no setting. Text includes characters produced by one dead key followed by a
base key, using the Compose data for `waldod`'s locale (`LC_ALL`,
`LC_CTYPE`, then `LANG`). Direct keys take precedence. If Compose data is
unavailable, direct typing remains available; characters without a
supported sequence are refused with the active layout named. Only when the
session exposes no keymap does Waldo fall back to the standard XKB
environment (`XKB_DEFAULT_LAYOUT`, and optionally `XKB_DEFAULT_VARIANT`,
`XKB_DEFAULT_MODEL`, `XKB_DEFAULT_OPTIONS` and `XKB_DEFAULT_RULES`) in
`waldod`'s environment; with neither, Query reports the keyboard route
unavailable and says why.

A keymap the compositor sends that xkbcommon cannot compile is not replaced by
the XKB environment. [Keyboard refusals](usage.md#keyboard-refusals) says what
happens then, and when the layout changes while Waldo is typing.

Waldo presses the dead key and then the base key; the character arrives
only where the receiving application composes dead keys, which not every
application does. The clipboard-paste route offers the string itself, so
characters the layout cannot type arrive as they are.
[Text entry](usage.md#text-entry) describes how the automatic route chooses between accessibility, paste and
typing, and when each refuses.

## Installer settings

Installer settings are read from the environment of the `./install-local` or
`./uninstall-local` invocation only.

An upgrade needs none of them. It goes where your Waldo already is, whatever
the defaults below say, and keeps the runtime settings you installed it with. A
setting you give wins, and the installer says what it moves or changes. To drop
a runtime setting you installed with, give it with nothing after the `=`, as
in `WALDO_MODEL_IMAGE_FORMAT= ./install-local`. The settings file then decides
it, or the default where the file does not name it.
[Upgrading](installation.md#upgrading) has the details.

The variables that other programs read too, such as `XDG_CONFIG_HOME`,
`CARGO_HOME` and `CODEX_HOME`, choose where a first installation goes. They do
not move one you have.

The installer passes an explicit Cargo install root: the
default for a normal installation is `CARGO_INSTALL_ROOT`, then `CARGO_HOME`,
then `~/.cargo` (the usual Cargo location); Cargo's `install.root` configuration is not used.
Binaries land in `<root>/bin`, and that directory supplies the service and
proof clients regardless of the caller's `PATH`.

The installed service and MCP server use the configuration home and runtime
environment overrides from the installation. An agent the installer set up
takes that configuration from the installed plugin when it starts the server,
and any other agent from the settings the installer prints for it. An app that
keeps a server running goes on with the configuration it started with until you
quit the app. The installed programs find both in the
installer's record beside them, so `waldo` needs neither set in your shell.
Settings in that configuration home's `waldo/settings` apply to all three
binaries unless overridden.

The installer sets `WALDO_SOURCE_REVISION` for Cargo to the commit it builds,
for `waldo --version` to print. It is not yours to set.

Two of these settings say which Waldo `./uninstall-local` removes.
`WALDO_INSTALL_ROOT` has it remove the
[rehearsal](installation.md#rehearsal-installs) in that directory, and
`WALDO_CARGO_INSTALL_ROOT` has it look for a Waldo in that directory alone. Where
the installer's record is there, the record says where the rest is. Where it is
not, `WALDO_PLUGIN_HOME`, `WALDO_MARKETPLACE`, `WALDO_SERVICE_FILE` and
`WALDO_PROFILE_FILE` each say where to find that part, as does `WALDO_CODEX_HOME`
for a rehearsal. [Removing Waldo](installation.md#removing-waldo) says when to
give them, what is taken away and what is left.

Rehearsals use `<install root>/home/.config` and default to a private socket
beneath `WALDO_RUNTIME_DIR`.

| Setting | Default | Effect |
| --- | --- | --- |
| `WALDO_INSTALL_ROOT` | unset | Names a disposable installation tree for a [rehearsal install](installation.md#rehearsal-installs) that leaves your installed service alone. In a rehearsal, the Cargo install root, plugin home, Codex marketplace manifest, service file, environment file and Codex home default beneath it; the other settings keep the defaults their rows give. |
| `WALDO_CARGO_INSTALL_ROOT` | `${CARGO_INSTALL_ROOT:-${CARGO_HOME:-~/.cargo}}` | Cargo install root; binaries land in `<root>/bin`. Rehearsal default: `<install root>/cargo`. A rehearsal is refused where the directory holds a Waldo that is not part of it. Relative paths are resolved from the invocation directory. |
| `WALDO_MARKETPLACE_NAME` | `waldo` | Name given to a marketplace manifest the installer creates. New and existing marketplace names must match `^[A-Za-z0-9_-]+$`. An existing manifest keeps its own name and owner, and the plugin is registered under that name. If Claude Code already uses the name at a different root, choose that root's plugin directory, or set a new plugin parent and unused marketplace name. |
| `WALDO_MARKETPLACE_OWNER` | your login name | Owner name given to a marketplace manifest the installer creates. |
| `WALDO_PLUGIN_HOME` | `${XDG_DATA_HOME:-~/.local/share}/waldo/plugins/waldo` | Where the plugin source is copied for the agents' marketplaces. Each install replaces the directory's contents, so it must be absent, empty or an earlier Waldo plugin copy, and outside the checkout. Its parent directory is the Claude Code marketplace, whose manifest `<parent>/.claude-plugin/marketplace.json` keeps any other plugins it lists. |
| `WALDO_MARKETPLACE` | `~/.agents/plugins/marketplace.json` | The Codex marketplace manifest. For a custom marketplace, use `<marketplace root>/.agents/plugins/marketplace.json`. The installer registers the root with Codex. If the plugin directory lives outside the root, the marketplace uses a link beneath it. Other plugin entries are kept. |
| `WALDO_SERVICE_FILE` | `$XDG_CONFIG_HOME/systemd/user/waldod.service` where `XDG_CONFIG_HOME` is an absolute path, else `~/.config/systemd/user/waldod.service` | Where the user service file is written. Use the name `waldod.service`. If the user manager already loads a writable unit from a different path, use that path. For a read-only unit, choose a writable path earlier in the user manager's search order (`systemctl --user show -p UnitPath`). If the user manager reports a mask, run `systemctl --user unmask waldod.service` before retrying. If only the configured file resolves to `/dev/null`, choose a writable, unmasked path. When no unit already takes precedence, systemd can link the configured file into its search path. The file must be accessible whenever the user manager starts. |
| `WALDO_PROFILE_FILE` | `${XDG_STATE_HOME:-~/.local/state}/waldo/environment.json` | Where the installer writes the [environment file](installation.md#the-environment-file), which says what the last installation found and proved. |
| `WALDO_CODEX_HOME` | `<install root>/codex` | Rehearsal installs with `codex` present only: the Codex home the plugin is installed and proved in. |
| `WALDO_CODEX_AUTH_SOURCE` | `${CODEX_HOME:-~/.codex}/auth.json` | Rehearsal installs with `codex` present only: the existing Codex login linked into that home. |
| `WALDO_ANTIGRAVITY_AUTH_SOURCE` | `~/.gemini/antigravity-cli/antigravity-oauth-token` | Rehearsal installs with `agy` present only: the existing Antigravity CLI login linked into `<install root>/home/.gemini/antigravity-cli`. The plugin is installed and proved under that home, in `<install root>/home/.gemini/config/plugins/waldo`. |
| `WALDO_RUNTIME_DIR` | `$XDG_RUNTIME_DIR/waldo-install-<hash>` | Rehearsal installs only: the runtime directory holding the temporary controller socket. |
