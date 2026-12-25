---
description: What ./install-local does, how it proves the installation in each supported agent, upgrading, removing Waldo, and rehearsal installs
---

# Installing Waldo

Run `./install-local` from a terminal inside your Niri session; the
[README](../README.md#requirements) lists what it needs. It takes no
arguments: `./install-local --help` or `-h` alone prints how it is used, and
any other argument is refused, in both cases before anything is built or
changed. Its settings are environment variables, listed under
[Installer settings](configuration.md#installer-settings).

The installer proves the installation in each supported agent with a turn
that sends a screenshot to that agent's service: Claude Code's to Anthropic,
the Codex CLI's to OpenAI and the Antigravity CLI's to Google. The
screenshot is of an empty private desktop the installer starts for the
purpose. No agent looks at your own desktop, because an agent needs
[your permission](permission.md) for that.

The installer:

1. looks on `PATH` for the supported agents, which are `claude`
   (Claude Code), `codex` (the Codex CLI) and `agy` (the Antigravity CLI),
   and checks that each present agent's marketplace manifest, where it has
   one, is a readable JSON manifest with a valid name;
2. builds and installs `waldod`, `waldo` and `waldo-mcp` with `cargo install`
   (into `~/.cargo/bin` by default);
3. installs and starts the `waldod` user service;
4. copies the plugin to `~/.local/share/waldo/plugins/waldo`;
5. for each supported agent on `PATH`, installs the plugin in that agent and
   proves it with one real headless turn on a private desktop, which ends
   once every agent has been proved; and
6. records what it found and proved in the
   [environment file](#the-environment-file).

Every agent on `PATH` is installed and proved, even after another has
failed, and the installation fails if any of them fails, naming each one
and what went wrong
([If the installation fails](#if-the-installation-fails)). With none on
`PATH`, the installer
[proves the MCP server itself](#without-a-supported-agent) in step 5.

A normal installation, as opposed to a [rehearsal](#rehearsal-installs), ends
by printing how to
[connect any other agent](connecting-another-agent.md) that speaks MCP,
whether or not a supported one is present.

Where the machine lacks something a private desktop needs, such as Xvfb, the
installer still installs Waldo and the plugin, but no agent is asked to try
it. It says so and names what is missing. Where the controller says it can run a
private desktop and the one for the proofs does not start, the installation
fails with the controller's reason.

## The proof turn

Each agent's turn runs from an empty private directory and gets the same
request to Query and then Observe the private desktop started for the
proofs, naming it in both requests. The installer requires the transcript to
show exactly one Observe call with an image of that desktop, no Act or Stop
call, and the completion marker `MCP_IMAGE_PROOF_OK`.

The installer says which agent it has turned to before each turn, since the turn
can take a few minutes and prints little or nothing.

If an agent's proof is still running after five minutes, the installer
terminates the turn, allowing up to five seconds for it to shut down.
The installer names the agent that timed out and continues with the
remaining agents. If an agent command fails before the deadline, the
installer reports its exit status. Either way it passes on what the agent said
last, such as that you are not signed in.

## Checking the installation

`waldo --version` prints the release and, where your checkout is a Git one, the
commit it was built from, with `-modified` after a commit whose checkout had
changes of its own.

A normal installation ends by printing a command that queries the controller
from a shell. Add `--include-windows` to include the live desktop's window
list.

The installer records what it was given and where it put things in
`share/waldo/installation.json`, beside the `bin` directory the programs are
in. The programs read their configuration home and any overrides there, so
`waldo` in any shell uses the same controller and the same permissions as your
agents.

An agent starts the plugin's `waldo-mcp` by absolute path with the
installation's runtime overrides. Many apps keep that server running from one
session to the next, so after an upgrade a new session can still have the old
one, until you quit the app.

## The environment file

The installer writes what it found and proved to
`${XDG_STATE_HOME:-$HOME/.local/state}/waldo/environment.json`, or to the file
`WALDO_PROFILE_FILE` names. A [rehearsal](#rehearsal-installs) keeps its own in
its directory. To see what was proved, with the file in its usual place:

```sh
jq '.installation | {available, plugin_loaded, mcp_image_delivery, server_proof, proof_limitation, diagnostic}' \
    ~/.local/state/waldo/environment.json
```

What the fields hold depends on how the installation went:

| Field of `installation` | Every agent on `PATH` proved | No supported agent on `PATH` | No private desktop on this machine | Failed or interrupted |
| --- | --- | --- | --- | --- |
| `available` | `true` | `true` | `true` | `false` |
| `plugin_loaded`, `mcp_image_delivery` | `true` | `false` | `false` | not there |
| `server_proof` | `null` | The result of [the server's own check](#without-a-supported-agent) | That result with no supported agent on `PATH`, otherwise `null` | not there |
| `proof_limitation` | `null` | `null` | What a private desktop lacks here | not there |
| `agents` | Each agent with its version and the summary of its proof turn | Each agent as `{"present": false}` | Each agent with its version, and no proof | not there |
| `diagnostic` | not there | not there | not there | The step that failed, and the reason where the installer knows it |

An agent that is not on `PATH` is `{"present": false}` in every case but the
last. The command above prints `null` for a field that is not there.

A successful installation also records the commit it was built from, whether the
checkout had changes of its own, and the path and checksum of `waldo-mcp`, and
fails where it cannot obtain them. Beside `installation`, the file then has the
live desktop's outputs with their scale and transform, its keyboard layouts and
its capabilities, from the installer's own `waldo query`, which takes no picture.
Of the capabilities, only Niri IPC, which that query uses, and the private
desktop, where the proofs ran on one, are marked available. Any other that
Query reports as available is marked as not exercised, and one it reports as
unavailable keeps Query's reason. Use Query to see what the controller offers
now.

Once building has begun, a failure at any later step replaces the whole file.
An interruption does too, and its `diagnostic` says that nothing needs
correcting, unless an agent had failed before it. A refusal before building
leaves the file as it was, as for an argument, a missing command, no Niri
session, an unsuitable setting or an unreadable marketplace manifest.

## Upgrading

1. Pull the new changes into your checkout.
2. Run `./install-local` again from a terminal inside your Niri session. It
   goes through every step above, and restarts the `waldod` service, which ends
   any private desktop still running. It needs none of the
   [settings](configuration.md#installer-settings) you installed with.
3. Quit each app you use an agent in, and open it again. Many apps keep Waldo's
   server running from one session to the next, and go on with the old one
   until you quit them.

The installer finds the Waldo your `waldod` service runs, or else the one in the
usual Cargo directory, and prints where it is. Everything goes back where it
was, from any shell, and the runtime settings you gave before are kept and
listed.

If you do give a setting, it wins. The installer then says what moves, and from
where to where. What was in the earlier place stays until you run
`./uninstall-local`, which clears both.

A runtime setting you change takes effect when the service restarts. If the
installer stops before that, `waldo` goes on reaching the running service as
before, and the next `./install-local` makes the change without being given it
again. To drop the change, give the setting its earlier value. An upgrade that
moves the programs is different: give `WALDO_CARGO_INSTALL_ROOT` again after an
interruption, or the next run goes back to the earlier directory.

Only `WALDO_` settings move anything. Where your shell has another
`XDG_CONFIG_HOME`, `CLAUDE_CONFIG_DIR` or `CODEX_HOME` than Waldo was installed
with, the installer says so and stays with the first. To change over, run
`./uninstall-local` and then `./install-local`. Your settings and the permissions
you gave for good stay in the earlier configuration home, and are not used from
the new one.

An installation made before the installer kept a record is found too, by its
service, its environment file and your agents' marketplaces. Two things leave no
trace: an environment file you had put somewhere else is written in the usual
place this time, and the plugin goes into the Claude Code and Codex CLI
directories of the shell you run this in.

Other plugins in the marketplaces the installer writes to keep their entries.

## Removing Waldo

Run `./uninstall-local` in your checkout. It needs no settings, even if you
installed with some: it goes by what the installer recorded, including the
places it used before an upgrade with other settings. Only an installation
[without a record](#removing-an-installation-without-a-record) can need them. If you deleted the
checkout, clone Waldo again and run it there. It does not have to be the same
version.

It removes:

- the plugin from each supported agent, with the marketplace the installer made
  for it;
- the `waldod` service, which ends any private desktop still running;
- `waldod`, `waldo` and `waldo-mcp`; and
- the plugin copy, the environment file, the installer's own record, and the
  directories the installer made, where nothing else is in them.

It ends by listing what it left, and why:

- **Your settings and the permissions you gave for good** are yours, and are
  there if you install Waldo again. An agent you allowed always then goes ahead
  without asking. To be asked again, delete `waldo/permissions` in your
  configuration home, which is `~/.config` unless you set another.
- **A marketplace file with other plugins in it, or one the installer did not
  make**, keeps everything but Waldo's entry.
- **Anything it cannot tell is Waldo's**, such as a `waldo` program that Cargo
  has no record of installing.
- **What you set up yourself in an agent**, such as an MCP server entry, a link
  to the skill, or approvals for Waldo's tools, is for you to take out.

If an agent's command is missing or fails, the rest is still removed. The
uninstaller then names that agent, prints the command to run once it works, and
exits with status 1. If the service cannot be stopped or Cargo cannot delete the
programs, it stops there, and prints the command to run once you have put that
right. If you interrupt it with Ctrl+C, it prints the command that finishes the
removal.

### Removing an installation without a record

An installation made before the installer kept a record is found as an
[upgrade](#upgrading) finds it. Nothing shows who made its marketplace files and
directories, and the uninstaller goes by what is in them, as it also does once
you have upgraded such an installation. A marketplace file that lists no plugin
but Waldo, and otherwise holds only what the installer writes, is removed. So
are the directories Waldo was in, where they are named `waldo` or held such a
file, and nothing else is in them.

If you installed it with any of `WALDO_PLUGIN_HOME`, `WALDO_MARKETPLACE`,
`WALDO_SERVICE_FILE` and `WALDO_PROFILE_FILE`, give the same ones again. Here a
setting you give decides where that part is looked for, before anything the
uninstaller finds by itself. They matter most where the environment file was
somewhere else, which leaves no trace, and where an earlier removal was cut
short, which can have taken away what led to the other parts.

### Removing one of several

An upgrade that moves Waldo leaves the earlier programs where they were, so a
computer can have more than one. To remove one of them, name the directory whose
`bin` holds its programs. For programs in `~/.cargo/bin`:

```sh
WALDO_CARGO_INSTALL_ROOT=~/.cargo ./uninstall-local
```

Say an upgrade moved Waldo from `~/.cargo` to `~/waldo`:

- Naming `~/.cargo`, the earlier place, removes the programs there. The Waldo in
  `~/waldo` keeps its programs, its plugin, its service and its environment
  file.
- Naming `~/waldo`, the later place, clears both, because a Waldo is also removed
  from every place an upgrade moved it from. If you have since moved Waldo back
  to `~/.cargo`, only `~/waldo` is cleared. The Waldo your service runs is never
  removed unless you name its own directory, or none.
- If there is no Waldo in the directory, nothing is removed, and the uninstaller
  says where it found one. The exception is a removal that was cut short after
  the programs had gone: the rest of that Waldo is then removed, if its plugin
  copy is in the usual place or where `WALDO_PLUGIN_HOME` says.

## If the installation fails

The installer prints what went wrong and at which step, and does not undo the
steps already done. Put the cause right and run `./install-local` again: it
starts from the first step.

If you interrupted it with Ctrl+C, there is nothing to put right unless an
agent's plugin installation or proof had already failed. The installer names any
that had.

Until you run it again, what you have depends on where it stopped:

- **Before building**, as for a missing command or no Niri session: nothing has
  changed.
- **While building**: the programs already built have replaced the earlier
  ones, and the service still runs the version it was started with, with the
  settings it had.
- **When the controller does not answer, or the private desktop for the proofs
  does not start**: the new programs, the service and the copy of the plugin
  are in place, but no agent has been given that copy. The service's log is in
  `journalctl --user -u waldod`.
- **When an agent's plugin installation or proof fails**: the programs, the
  service and the plugin stay installed, and you can use Waldo in every agent
  the installer did not name. The one it named may have the plugin, but has not
  been shown to work. If you are not signed in to that agent, sign in before
  you run the installer again.

The steps for connecting another agent are printed only when the installation
succeeds.

## Without a supported agent

Where none of the three is on `PATH`, the installer connects to `waldo-mcp`
as an MCP client. It starts the server with the command and environment
variables it then prints for your own agent, and passes nothing else but
`HOME` and `PATH`. So the check covers the connection you are about to set
up, up to your agent itself. It sends nothing to anyone.

The installer has the server Query the empty private desktop it started for
the purpose and Observe that desktop's output. The installation fails unless
the server returns a picture of that desktop.

Where the machine lacks something a private desktop needs, such as Xvfb, the
installer takes no picture. It has the server answer a Stop, which shows that
the server reaches the controller, and names what is missing. Where the
controller says it can run a private desktop and it does not start, the
installation fails with the controller's reason. The
[environment file](#the-environment-file) records the result of the check.

No check shows that your agent passes a tool's pictures to its model. If the
agent says in your first session that it cannot see a picture,
[Connecting another agent](connecting-another-agent.md#if-it-doesnt-work)
says what may help.

## Supported agents

### Claude Code

The installer registers the plugin with Claude Code through a directory
marketplace whose root is the plugin copy's parent,
`~/.local/share/waldo/plugins`, then installs and updates `waldo` from it.
The proof turn runs with Claude Code's built-in tools removed, Waldo's
read-only `query` and `observe` tools pre-approved and permission prompts
turned off, so any other tool call is denied unless your own Claude Code
settings (permission rules, hooks or permission mode) allow it. The turn
passes only when its transcript shows the plugin loaded from the
marketplace, its reported version, its manifest and MCP configuration
matching the installed copy byte for byte, every file of its skills matching
the copy's, and its MCP server connected.

### Codex CLI

The installer adds `waldo` from Codex's personal marketplace by default.
With a custom `WALDO_MARKETPLACE`, it registers that marketplace in Codex
first so later sessions can find it. The plugin Codex installs must have the
exact version being installed, with matching plugin and MCP manifest bytes and
skill files. The proof turn runs `codex exec` in a read-only
sandbox.

### Antigravity CLI

The installer installs the plugin with `agy plugin install`, which copies it
to `~/.gemini/config/plugins/waldo`, replacing an earlier copy. `agy plugin
list` must then show the exact version being installed as enabled, and the
manifest, MCP configuration and every skill file it holds must match. The
proof turn runs `agy -p` with its terminal sandboxed, Waldo's `query` and
`observe` tools allowed and `act` and `stop` denied; any other tool asks for
approval, which a headless turn cannot obtain. The CLI saves every tool
result's image to a file beside the conversation, and its transcript names
only that file. It also shows the model an image in the turn, if it has 10,240
bytes or fewer and about 4.19 million pixels or fewer; the model has to open the
file of any other. The turn passes only where the Observe result names such a
file and the file holds a WebP or a PNG, and the recorded summary counts these as `saved_images`. It does not show
whether the model saw the image. That screenshot stays with the conversation,
as any Antigravity CLI session's images do.

## Rehearsal installs

Set `WALDO_INSTALL_ROOT` to a disposable directory to rehearse an installation
without touching your real one. Leave `WALDO_PLUGIN_HOME`, `WALDO_SERVICE_FILE`,
`WALDO_MARKETPLACE` and `WALDO_PROFILE_FILE` unset: a rehearsal writes wherever
they point, over your real files too. A rehearsal installs into that tree, uses its
own controller socket, leaves your installed service and your agents'
configuration alone, and removes its temporary controller on exit. The
private socket is used only when `WALDO_SOCKET_PATH` is not already set: a
value inherited from your environment is used as given, so unset it first if
it names your live controller's socket.

Each agent is proved without changing its real configuration. Claude Code
runs as you and loads the plugin being tried for the proof turn only, with
`claude --plugin-dir`. The Codex CLI and the Antigravity CLI run with the
rehearsal's own home directory (and, for Codex, its own Codex home), where
the plugin is installed and proved; your existing login for each is linked
in from `WALDO_CODEX_AUTH_SOURCE` and `WALDO_ANTIGRAVITY_AUTH_SOURCE` and the
links are removed on exit. A relative login path is resolved from the
installer's invocation directory. The Antigravity CLI can keep its login in the
desktop's keyring instead of that file, and its proof in a rehearsal then fails.

Existing runtime and socket-parent directories that are separate from the
binary and plugin installation destinations keep their permissions. They
must belong to your user and have mode 0700; unsuitable ones are refused
before the service file is written. A directory shared with a binary
installation destination is made private by the binary installation stage,
so keep these paths separate. Cleanup removes only directories the
rehearsal created.

To rehearse the removal too, run `./uninstall-local` with the same
`WALDO_INSTALL_ROOT`, and the same `WALDO_CARGO_INSTALL_ROOT` if you set one.
Neither script accepts a `WALDO_CARGO_INSTALL_ROOT` that holds a Waldo from
outside the rehearsal: each stops, says so and changes nothing.
It takes the rehearsal's programs, plugin and service file
out of that tree, and leaves your installation and your agents alone. What is
left of the directory is yours to delete.
