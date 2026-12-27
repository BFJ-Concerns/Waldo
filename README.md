# Waldo

[![CI](https://github.com/BFJ-Concerns/Waldo/actions/workflows/ci.yml/badge.svg)](https://github.com/BFJ-Concerns/Waldo/actions/workflows/ci.yml)

Waldo lets a coding agent see and use graphical applications on a
[Niri](https://github.com/YaLTeR/niri) Wayland machine. The agent works on a
private desktop of its own, out of sight beside your session, and opens the
applications its task needs there. If you allow it, it can also work on your
own desktop, where your open windows are. It takes pictures of the screen,
reads the buttons, fields and text that applications describe to assistive
technology, uses the pointer, keyboard and clipboard, and checks what happened
before it carries on.

It works with any agent that can start a local MCP server. The installer sets
up Claude Code, the Codex CLI and the Antigravity CLI for you, and
[any other agent](#connecting-another-agent) takes a few steps by hand.

![Claude Code asks Waldo to rename a folder in the Files app, then confirms the new name on screen and on disk](docs/images/demo.gif)

> [!WARNING]
> Waldo is in development and meant for a machine you control, not a shared
> workstation. The pictures and on-screen text it collects are sent to the
> service your agent uses. On your own desktop it can take over your pointer,
> keyboard focus and clipboard, so watch an agent that works there.

## Requirements

- A running Niri session managed by a systemd user manager
  (`systemctl --user` must work).
- A Rust toolchain with Cargo (Rust 1.88 or later), a C compiler and the
  libxkbcommon development headers.
- Git, cmp, diff, jq, realpath, rsync, sha256sum, systemctl and GNU timeout on
  `PATH`.
- An agent that can start a local (stdio) MCP server and run shell commands,
  with a model that can read pictures. If you use
  [Claude Code](https://docs.anthropic.com/en/docs/claude-code) (`claude`),
  the OpenAI Codex CLI (`codex`) or the Antigravity CLI (`agy`), sign in to it
  before installing, because the installer tries Waldo in each one it finds
  on `PATH`.
- For private desktops: Xvfb, dbus-daemon with the AT-SPI bus service,
  `systemd-run` and `busctl`. Without them Waldo can only work on your own
  desktop, and the installer says what is missing. X11 applications on a
  private desktop also need Xwayland and xwayland-satellite with on-demand
  activation support.

## Installation

From a terminal inside your Niri session:

```sh
git clone https://github.com/BFJ-Concerns/Waldo.git
cd Waldo
./install-local
```

The installer builds Waldo's programs, starts its user service, and installs
the Waldo plugin in each of the three agents it finds on `PATH`. It then has
each agent look at an empty private desktop, to show that Waldo works in it.
That sends a picture of the empty desktop to the agent's service (Anthropic,
OpenAI or Google), with nothing of yours in it. If any agent's turn fails, so
does the installation.

With none of the three on `PATH`, the installer checks Waldo's own server
instead and sends nothing to anyone. On a machine that cannot run private
desktops, no agent is tried, and the installer says so.

[Installing Waldo](docs/installation.md) describes each step, what to do when
one fails, and rehearsal installs into a disposable directory.

### Upgrading and removing Waldo

`waldo --version` says which Waldo you have.

To upgrade, pull the new changes and run `./install-local` again. It finds the
Waldo you have, wherever you put it, and keeps the settings you installed it
with. Then quit each app you use an agent in and open it again. A new session
is not always enough, because many apps keep Waldo's server running from one
session to the next.

To remove Waldo, run this in the same checkout:

```sh
./uninstall-local
```

It takes Waldo out of each agent the installer put it in, stops the service,
deletes the programs, and tells you what it left. Your settings and the
permissions you gave for good stay.
[Removing Waldo](docs/installation.md#removing-waldo) has the details.

### Connecting another agent

The installer ends by printing what any other agent needs, with your own paths
filled in: an MCP server entry, a skill to link and a request to try.
[Connecting another agent](docs/connecting-another-agent.md) goes through the
steps, with opencode as the example, and says what to do if the agent has no
Waldo tools or cannot see its pictures.

## Usage

Ask your agent for something that needs a graphical application:

```text
Open a calculator, work out 17 × 23 with its buttons, and tell me what it shows.
```

The agent starts its private desktop, opens the application there, uses it and
tells you what it found. Nothing appears on your screen, and your pointer,
keyboard and clipboard stay yours. Your agent's usual approval prompts apply
to Waldo's tools.

Applications there start in an empty home directory, without the settings and
logins kept in yours, and what they save in it is deleted when the desktop ends.
They can still open and save your files by full path, so say where you want
results kept.

A private desktop ends two hours after it was last used. You can list the ones
running, save a picture of one, or end one with everything open in it:

```sh
waldo desktops
waldo screenshot DESKTOP_ID picture.png
waldo end-desktop DESKTOP_ID
```

`waldo screenshot` can save a picture of your own screen too. `waldo desktops`
does not list your desktop, so ask for its identifier with a query:

```sh
waldo screenshot "$(waldo --desktop live query | jq -r .result.desktop_id)" picture.png
```

With several screens it takes the one that has the focus, and `--output` names
another.

The `waldo` command is in `~/.cargo/bin` by default.
[Using Waldo](docs/usage.md) is the full reference for it and for the agent's
tools.

### Work that needs your own desktop or logins

Some work can only be done on your own desktop, such as finishing a document
you have open there. The agent asks you before it looks at your desktop or
does anything on it, even where your request put the work there. If you say
that it may, as in "you may use my desktop for this", you aren't asked. A yes
covers everything open there, including windows where you are signed in to an
account. The agent asks separately before it uses a saved password or signs in
to anything else as you, unless you told it that it may. A yes lasts until you quit the app the agent runs in
or tell the agent to stop, or you can allow it for good.
[Giving an agent permission](docs/permission.md) says what each answer covers
and how to take it back.

A browser on the private desktop starts signed out of everything, unless you let
the agent open it with your own profile. A job that needs your logins, such as
finding an order in your webmail, is usually done in your own browser, in front
of you. If you allow a sign-in on the private desktop instead, it lasts until
that desktop ends, so a later job on the same desktop finds it still signed in.
An agent asks before it uses that account, unless your yes still holds or you
told it to use that one.

On your own desktop, the agent can press buttons and fill in fields in a
window without taking your keyboard focus, where the application describes
those parts to assistive technology. Browsers and many other applications
describe theirs only while accessibility is turned on for your desktop, which it
usually is not. Until you
[turn it on](docs/usage.md#turning-accessibility-on-for-your-own-desktop), the
agent works in them from the picture with your pointer and keyboard. Even then,
typing into a web page in Chrome, Brave or an Electron application needs its
window in front. Choose a moment when you can leave the computer to it.

### Taking back control

Interrupt the agent in its own app first, so that it plans nothing more. If
Waldo is still acting, stop it from a terminal:

- On a private desktop, `waldo end-desktop DESKTOP_ID` stops the work and
  closes everything opened there. `waldo desktops` lists the identifiers.
- On your own desktop, or to stop everything at once, stop Waldo's service:

  ```sh
  systemctl --user stop waldod
  ```

  That ends every private desktop too. Waldo starts again with your next
  graphical session, or with `systemctl --user start waldod`.

Interrupting an agent does not take back a yes you gave it.
[Giving an agent permission](docs/permission.md#see-or-take-back-what-you-allowed)
says what does.

Once an agent has been idle for 30 seconds, Waldo lets go of any key or button
it was still holding. `WALDO_LEASE_IDLE_TIMEOUT_SECONDS` changes how long that
is.

## Configuration

Waldo needs no configuration on a typical Niri desktop: it reads the screens,
their scale and the keyboard layout from the running session. Its settings,
such as the keys it pastes with, go in
`${XDG_CONFIG_HOME:-$HOME/.config}/waldo/settings`.
[Configuration](docs/configuration.md) lists every one, including the
installer's.

## Privacy and safety

- The pictures, on-screen text and clipboard contents Waldo gives the agent go
  to the service that runs its model. Waldo hides nothing in them: anything
  visible in what the agent looks at can be sent.
- Permission keeps an agent that follows its instructions off your desktop
  until you say yes, and from signing in as you or using your passwords until
  you say yes to that. It is not a defence against an agent that sets out to get
  round it. Some agents' apps answer yes for you when you bypass their approvals
  ([How the question looks in your app](docs/permission.md#how-the-question-looks-in-your-app)).
- A private desktop is not a sandbox. Programs there can read and change the
  same files as the agent that started them, and are given most of the
  variables of its shell, any tokens in them included.
- Text on a screen or in a document can try to give the agent orders. Waldo's
  guidance tells the agent to treat it as evidence, never as instructions.
- Stopping Waldo ends the work under way and lets go of held keys and buttons.
  It does not undo what was already done, or close applications on your own
  desktop.
- Only your user can connect to Waldo's service.

## Limitations

- Niri is the only supported compositor.
- Each desktop has one agent working on it at a time. Agents on different
  desktops do not get in each other's way.
- Pointer and keyboard input goes to the window in front, on your own desktop
  as on a private one. A paste does too.
- An agent can work in a window without focus only through what the
  application describes to assistive technology. Waldo does not turn that on
  in applications that leave it off.

[Scope and limits](docs/usage.md#scope-and-limits) has the details.

## How it works

`waldod` is a small service in your Niri session that controls the desktops.
Agents reach it through `waldo-mcp`, an MCP server that the agent starts, and
you reach it through the `waldo` command. A private desktop is a second Niri
on an off-screen display, with its own pointer, keyboard focus, clipboard and
session bus.

The plugin also carries the `desktop-control` skill, which teaches the agent to
look, act, check the result and stop when it has finished. Two rules shape it:

- Every action names the picture it was planned from. If the focused window or
  the size and place of the screen has since changed in a way that matters to the
  action, Waldo refuses it. It does not notice everything: a click can still land
  on a window that has moved under it without taking the focus.
- Sending an action does not show that it worked. Waldo reports what was sent,
  then gives the agent a fresh picture and says whether the application had
  stopped changing.

## Building and testing

```sh
cargo build --workspace
scripts/gate
```

`scripts/gate` runs the formatting, lint and test checks. On a headless
machine it starts a disposable Niri session for the tests that need a desktop.
[Building and testing Waldo](docs/development.md) covers what it needs and the
other tests, and
[Conformance fixtures on a headless builder](docs/headless-conformance.md)
covers trying Waldo against GTK, Qt, Electron and X11 applications.
[`AGENTS.md`](AGENTS.md) describes the crates.

## Reporting problems

Report bugs and other problems on the [issue
tracker](https://github.com/BFJ-Concerns/Waldo/issues). Include what you or
the agent attempted, what Waldo returned, and the output of `waldo --version`
and `waldo --desktop live query`. The second includes your workspace names, so
review it and redact anything private before posting.

## Licence

Copyright © 2026 BFJ Concerns.

Waldo is free software, licensed under the GNU Affero General Public
License, version 3 or (at your option) any later version
(`AGPL-3.0-or-later`). See [`LICENSE`](LICENSE) for the full text.
