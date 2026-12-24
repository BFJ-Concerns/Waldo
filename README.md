# Waldo

[![CI](https://github.com/BFJ-Concerns/Waldo/actions/workflows/ci.yml/badge.svg)](https://github.com/BFJ-Concerns/Waldo/actions/workflows/ci.yml)

Waldo lets a coding agent see and use graphical applications on a Niri
Wayland machine. With Waldo installed, a Claude Code, Codex CLI or
Antigravity CLI session works on a private desktop of its own beside your
session, launching the applications its task needs there, or, with your
permission, on your live desktop, where the applications you already have
open are. On either it can take
screenshots of outputs and windows, read an application's accessibility
tree, and drive the pointer, keyboard, clipboard, windows and workspaces —
then check what actually happened before it carries on.

Any other agent that can use MCP servers can work with Waldo too:
[Connecting another agent](#connecting-another-agent) says how.

![Claude Code asks Waldo to rename a folder in the Files app, then confirms the new name on screen and on disk](docs/images/demo.gif)

> [!WARNING]
> Waldo is in development and meant for a machine you control, not a shared
> workstation. On any desktop, the screenshots and on-screen text it collects
> are sent to the agent's model. On your live desktop its actions take your
> own pointer, keyboard focus and clipboard, so watch an agent that works
> there.

## How it works

Waldo is a small controller with two clients:

- `waldod` is the controller. It runs as a systemd user service inside your
  Niri session and serves a private Unix socket.
- `waldo-mcp` is an MCP server that the Waldo plugin starts for the agent. It
  exposes five tools: `query`, `observe`, `act`, `stop` and `permission`, and
  any other MCP client can launch it as well
  ([Other MCP clients](docs/usage.md#other-mcp-clients)).
- `waldo` is a command-line client for the same protocol. The agent uses it
  to launch programs onto its private desktop, and you can use it to list,
  capture and end private desktops, to reproduce what an agent did and to
  diagnose problems.

The plugin also ships the `desktop-control` skill, which teaches the agent the
control loop: Query, Observe, one Act batch grounded on that observation,
inspect the receipts and the returned image, ground the next batch on a fresh
observation, and Stop when done.

A session that names no desktop is put on its own private desktop: a
second Niri that `waldod` runs on an off-screen display, with its own output,
input seat, clipboard, session bus and accessibility bus, so nothing the agent
does there is drawn on your screen or touches your pointer, focus or
clipboard. The first Query or Observe that names it starts it, and the agent
launches the applications its task needs into it with `waldo launch`. Under
MCP 2026-07-28, which has no session, every such request starts a desktop of
its own, so the agent names the one it works on by the `desktop_id` its first
result carries. The
desktop outlasts the agent's Stop and its connection to the controller. It
ends, with every application launched into it, once it has gone unused for
two hours, when its compositor stops, when you end it with
`waldo end-desktop`, or when the controller stops. A session reaches your
live desktop only by naming it, and only once you have
[given permission](#giving-permission).

Waldo talks to each desktop through Niri's IPC socket, the wlr screencopy,
virtual-pointer and virtual-keyboard Wayland protocols, the ext or wlr
data-control protocol for the clipboard, and the AT-SPI accessibility bus. Each desktop has one driver at a time: the first
client to act on it holds that desktop's driving lease until it stops,
hands the lease over, disconnects or goes idle. Leases on different
desktops are independent, so one client can drive its private desktop while
another drives the live one.

### Design

- **Actions are grounded.** Every Act batch names the observation it was
  planned from, and before each action other than a wait or a capture,
  Waldo checks that desktop's current state against it. If the observed
  output's geometry has changed, the window or workspace an action targets
  has gone, or, for an action that depends on focus, the focused window has
  changed, the action is refused rather than landing somewhere else.
- **Results are evidence, not assumptions.** A receipt says whether an
  action was dispatched, which is not the same as the application acting on
  it. After visual actions, Waldo returns a fresh observation from bounded
  sampling; `completion_evidence` says whether the application settled, so
  the agent checks what actually happened.
- **One protocol, two clients.** The CLI and the MCP server speak one
  versioned wire schema, which `waldo schema` prints.
- **Tested from the outside in.** Beyond unit and live-session tests,
  `waldo-verification` drives the real binaries against disposable GTK, Qt
  and Electron applications and checks what each application received.

## Requirements

- A running [Niri](https://github.com/YaLTeR/niri) session managed by a
  systemd user manager (`systemctl --user` must work), which runs `waldod`.
- A Rust toolchain with Cargo (Rust 1.88 or later), a C compiler and the
  libxkbcommon development headers.
- An agent that can start a local (stdio) MCP server, with a model that can
  read pictures. The installer sets three up for you where it finds them on
  `PATH`: [Claude Code](https://docs.anthropic.com/en/docs/claude-code) as
  `claude`, the OpenAI Codex CLI as `codex`, and the Antigravity CLI
  as `agy`. Sign in to each of those on `PATH` before installing, because
  the installer proves Waldo in each one. You connect any other agent
  yourself, once Waldo is installed.
- Git, jq, realpath, rsync, sha256sum, systemctl and GNU timeout on `PATH`.
- For private desktops: Xvfb, dbus-daemon with the AT-SPI bus service,
  `systemd-run` and `busctl`. Without them Waldo still serves your live
  desktop, and Query's `private_desktop` capability says what is missing.
  X11 applications in a private desktop also need Xwayland and
  xwayland-satellite with on-demand activation support.

## Installation

From a terminal inside your Niri session:

```sh
git clone https://github.com/BFJ-Concerns/Waldo.git
cd Waldo
./install-local
```

The installer builds and installs `waldod`, `waldo` and `waldo-mcp` with
`cargo install`, starts the `waldod` user service, and installs the Waldo
plugin in each supported agent on your `PATH`. It then proves each agent with
one real headless turn that looks at an empty private desktop started for the
purpose, and the installation fails if any agent's proof fails. Each turn
sends a picture of that empty desktop to the agent's service (Anthropic,
OpenAI or Google). Nothing of yours is in it. On a machine that cannot run
private desktops, the installer skips the proofs and says so.

With none of the three on `PATH`, the installer checks Waldo's MCP server
itself instead and sends nothing to anyone. It ends by printing what to give
your own agent.

Run `./install-local` again to upgrade after pulling new changes. It takes
no arguments; `./install-local --help` prints how it is used and changes
nothing. [Installing Waldo](docs/installation.md) describes every step,
rehearsal installs into a disposable directory, and how each agent is
installed.

### Connecting another agent

The installer ends by printing these steps with your own paths filled in.

1. Add Waldo to your agent's MCP servers. Many agents keep them in a JSON
   file and take what the installer printed as it stands. It looks like this:

   ```json
   {
     "mcpServers": {
       "waldo": {
         "command": "/home/you/.cargo/bin/waldo-mcp",
         "env": {
           "XDG_RUNTIME_DIR": "/run/user/1000",
           "XDG_CONFIG_HOME": "/home/you/.config"
         }
       }
     }
   }
   ```

   If the file already lists other servers, add the `waldo` entry beside
   them. If your agent has a form or another file format, give it the same
   details: a local (stdio) server, that command, no arguments and those
   environment variables. Keep the variables even if they look unnecessary.
   Some agents pass almost none of their own environment to a server, and
   Waldo then can't start.

   In [opencode](https://opencode.ai), for example, one command does it:

   ```sh
   opencode mcp add waldo --global \
     --env XDG_RUNTIME_DIR=/run/user/1000 --env XDG_CONFIG_HOME=/home/you/.config \
     -- /home/you/.cargo/bin/waldo-mcp
   ```

2. If your agent loads skills, link Waldo's into the directory it loads them
   from. The directory may not exist yet, so create it first. For opencode:

   ```sh
   mkdir -p ~/.config/opencode/skills
   ln -s ~/.local/share/waldo/plugins/waldo/skills/desktop-control ~/.config/opencode/skills/
   ```

   For another agent, put its own skills directory in both lines. A link
   keeps the skill up to date when you upgrade.

   If it doesn't load skills, Waldo tells the agent where to read the same
   guidance from the MCP server.
3. Make sure `~/.cargo/bin` is on the `PATH` your agent runs with. It opens
   applications by running the `waldo` command there, so it also needs to be
   able to run shell commands. If you installed with `WALDO_SOCKET_PATH` set,
   start your agent with it set too, so that the command finds your
   controller.
4. Start a new session in your agent and ask:

   ```text
   Use Waldo to open a calculator on a private desktop, work out 17 × 23 with its buttons, and tell me what it shows.
   ```

   The pictures Waldo takes go to the service your agent uses.

If it doesn't work:

- **The agent has no Waldo tools.** Check that the command is the full path
  the installer printed and that the environment variables are there, then
  restart the agent. Waldo's server stops at once if it can't tell where its
  controller is.
- **Every Waldo tool fails.** Check that `systemctl --user status waldod`
  says the controller is running. If it isn't, start it with
  `systemctl --user start waldod`.
- **The agent says it can't see a picture.** Waldo sends WebP pictures, which
  some agents and models can't read. Add `WALDO_MODEL_IMAGE_FORMAT` with the
  value `png` to the environment variables from step 1, then restart the
  agent.
- **The agent gets a saved file instead of a picture, or says the picture is
  too large.** Some agents show their model only small pictures. Add
  `WALDO_MODEL_IMAGE_MAX_BYTES` in the same place, with the most bytes your
  agent shows. For the Antigravity CLI that is `10240`. Waldo then sends a
  larger picture in up to nine parts.
- **Neither helps.** Some agents don't pass a tool's pictures on to the model
  at all. Waldo needs one that does.

After an upgrade, start a new session in your agent. The settings stay the
same unless you installed with different ones.

## Usage

Start Claude Code, the Codex CLI, the Antigravity CLI or the agent you
connected, and ask for something that needs a desktop application, for
example:

```text
Open a calculator, work out 17 × 23 with its buttons, and tell me what it shows.
```

The agent loads the desktop-control skill, starts its private desktop,
launches the application there, observes it, acts in grounded batches, and
calls Stop when it has finished. The private desktop is the default. Your
agent's usual permission prompts apply to Waldo's tools.

A browser on the private desktop starts signed out of everything. If you allow
a sign-in there, it lasts until that desktop ends, two hours after it was last
used, so a later job on the same desktop finds it still signed in. A job that
needs your logins, such as finding an order in your webmail, is done in your
own browser, on your own desktop, in front of you. The agent [asks you
first](#giving-permission), and while it works it uses your pointer and takes
your keyboard focus, so choose a moment when you can leave the computer to it.

### Giving permission

Some tasks need your own desktop: a document you have open there, say, or
something its private desktop cannot run. Before an agent looks at your
desktop or does anything there, Waldo has its app ask you: one question, for
the whole desktop. After a yes the agent can see and use anything you have
open.

- Accept, and it holds until you quit the app the agent runs in, or take it
  back by telling the agent so. That can be longer than the session you gave
  it in. After you quit, an agent asks again, even in a conversation you
  resume. You may be asked again sooner if Waldo restarts within the app.
- Say always, and no agent that uses Waldo on this computer asks again. Your
  screen may then be sent to the service of whichever agent you use, without
  a question first. Claude Code offers this in the question. In the Codex CLI
  and the Antigravity CLI, tell the agent "always".
- Ask for the work to be done on your desktop in the first place, and the
  agent takes that as a yes for this once.

You are also asked before an agent uses your saved passwords or the accounts
you are signed in to, on its private desktop as on yours. Tell it to use one
in the first place, as in "sign in to the wiki with my saved password", and it
takes that as a yes for that one, this once. An agent you have allowed to use
your desktop can use whatever is already open and signed in there without
asking again. It asks before it opens anything else with your logins, such as
a program started with your own profile.

The Antigravity CLI asks in its own words, "Do you want to proceed?", with the
name of Waldo's tool. Your yes there covers as much as it does elsewhere: the
whole of your desktop, or all your saved passwords and accounts.

Waldo goes by what the app answers. The Codex CLI and the Antigravity CLI
answer yes for you when you run them with approvals bypassed, so there an
agent can use your desktop without your seeing a question. An app that cannot
show the question leaves the agent to ask you in the conversation.

If you say no, or nobody is there to answer, the agent leaves those things
alone and tells you what it could not do.

To see what you have allowed for good, or to take it back:

```sh
waldo permission
waldo permission live-desktop ask
waldo permission accounts ask
```

The change holds from an agent's next request. An agent you told yes for this
once can go on until you quit the app it runs in, unless you tell it to stop.

Waldo holds agents to this for your desktop, and refuses their requests until
there is a yes. For passwords and accounts it relies on the agent to say when
it needs them.
Neither is a defence against an agent that sets out to get round it.

### Applications on a private desktop

Applications on a private desktop start with a home directory of their own,
so they start without your settings or logins unless a launch points them
at yours, and anything saved in that home is removed when the desktop ends. They still see your files by their
full paths, so ask for results to be saved somewhere you choose.
[Launching onto a private desktop](docs/usage.md#launching-onto-a-private-desktop)
lists the environment such an application runs in.

To check the controller yourself, use the command-line client from Cargo's
bin directory (`~/.cargo/bin` by default):

```sh
waldo --desktop live query --include-windows
waldo desktops
```

The first prints your live desktop's state; the second lists the private
desktops running beside it.

[Using Waldo](docs/usage.md) is the reference for the MCP tools, the
command-line client, image coordinates and what Waldo's results mean.

### Taking back control

Interrupt the agent in its own session, with whatever its client provides
for that, so that it plans no further actions. When the agent's driving lease has been idle for 30 seconds
(`WALDO_LEASE_IDLE_TIMEOUT_SECONDS`), it lapses and Waldo releases any held
keys or buttons. A running batch keeps its lease. The idle interval starts
when the lease is acquired or handed over. It restarts when a batch ends
or Waldo handles a request from the holder for that desktop, including
Query or Observe. Only the connection that holds the lease can end it
with Stop.
A batch on a private desktop ends with the desktop: `waldo desktops` lists
the private desktops, and `waldo end-desktop DESKTOP_ID` ends one, cancelling
its batch and closing everything launched in it. To end a batch on your live
desktop, or everything at once, stop the controller:

```sh
systemctl --user stop waldod
```

That ends every private desktop too. The controller starts again with your
next graphical session, or with `systemctl --user start waldod`.

## Configuration

Waldo needs no configuration on a typical Niri desktop: it reads outputs,
scale, transforms and the keyboard layout from the running session. Settings
such as the controller socket, the lease idle timeout and the clipboard-paste
chord go in `${XDG_CONFIG_HOME:-$HOME/.config}/waldo/settings`.
[Configuration](docs/configuration.md) lists every setting, including the
installer's.

## Privacy and safety

- An agent asks before it looks at or works on your live desktop, as
  [Giving permission](#giving-permission) describes.
- Screenshots, accessibility names and values, and clipboard contents that
  Waldo returns through MCP enter the agent's model conversation. Waldo has
  no redaction: anything visible on the observed output can be sent.
- On a private desktop, actions use that desktop's own pointer, keyboard and
  clipboard, and its pointer and keyboard input land in its foreground;
  nothing reaches your screen or input. On your live desktop they use your
  pointer, keyboard focus and clipboard, and that input lands in your
  foreground. A clipboard read or write acts on the desktop's clipboard
  itself, which any program on that desktop can read. Stop cancels the current batch and
  releases held input; it does not close applications or undo earlier
  actions.
- The skill tells the agent to treat on-screen text, accessibility labels,
  clipboard contents and documents as untrusted evidence, never as
  instructions.
- The controller socket is private to your user, and the installation profile
  is written readable by you only.

## Limitations

- Niri is the only supported compositor.
  The installer installs and proves the plugin in each supported agent on
  `PATH`, and any agent's failure fails the installation. It can't check
  any other agent, which you connect and try yourself.
- On each desktop Waldo drives the foreground, with one driver at a time.
  Its pointer and keyboard input, a paste's chord included, go to the
  application in the foreground, and on your live desktop that foreground
  is yours. Clipboard reads and writes act on the desktop's clipboard,
  whichever application is in the foreground. An accessibility action
  reaches only an element of the window that had focus in the observation
  its batch cites, or of a window that observation named to read. The
  named window needs no focus, so an agent can press a button in it while
  you work in another. An action on an element of any other window is
  refused without dispatch. Query reports whether the
  controller can serve a private desktop, and why when it cannot.
- It is a development tool for your own machine, not for a shared
  workstation.

[Scope and limits](docs/usage.md#scope-and-limits) has the details.

## Building and testing

```sh
cargo build --workspace
scripts/gate
```

`scripts/gate` runs the formatting, lint and test checks. On a
headless machine it starts a disposable Niri session for the tests that
need a desktop. [Building and testing Waldo](docs/development.md) covers
prerequisites, the live tests and verification fixtures, and
[`AGENTS.md`](AGENTS.md) covers the crate layout. [Guidance for driving agents](docs/agent-guidance.md) lists what any
agent driving Waldo needs to be told.
[Headless conformance](docs/headless-conformance.md) covers running the
conformance campaign on a build machine, in one command through a container
or with the toolkit runtimes installed.

## Reporting problems

Report bugs and other problems on the
[issue tracker](https://github.com/BFJ-Concerns/Waldo/issues). Include what
you or the agent attempted, what Waldo returned, and the output of
`waldo --desktop live query`. That output includes your workspace names, so review it and
redact anything private before posting.

## Licence

Copyright © 2026 BFJ Concerns.

Waldo is free software, licensed under the GNU Affero General Public
License, version 3 or (at your option) any later version
(`AGPL-3.0-or-later`). See [`LICENSE`](LICENSE) for the full text.
