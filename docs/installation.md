---
description: What ./install-local does, how it proves the installation in each supported agent, and rehearsal installs
---

# Installing Waldo

Run `./install-local` from a terminal inside your Niri session; the
[README](../README.md#requirements) lists what it needs. It takes no
arguments: `./install-local --help` or `-h` alone prints how it is used, and
any other argument is refused, in both cases before anything is built or
changed.
Its settings are environment variables, listed under
[Installer settings](configuration.md#installer-settings).

Before you run it, clear anything sensitive from your screen. The
installer proves the installation in each supported agent with a turn that
sends a screenshot of one of your live outputs to that agent's service:
Claude Code's to Anthropic, the Codex CLI's to OpenAI and the Antigravity
CLI's to Google.

The installer:

1. looks on `PATH` for the supported agents — `claude`
   (Claude Code), `codex` (the Codex CLI) and `agy` (the Antigravity CLI) —
   and checks that each present agent's marketplace manifest, where it has one, is
   a readable JSON manifest with a valid name. New and existing marketplace
   names must consist of one or more ASCII letters, digits, underscores or
   hyphens;
2. builds and installs `waldod`, `waldo` and `waldo-mcp` with `cargo install`
   (into `~/.cargo/bin` by default);
3. installs and starts the `waldod` user service;
4. copies the plugin to `~/.local/share/waldo/plugins/waldo`;
5. for each supported agent on `PATH`, installs the plugin in that agent and
   proves it with one real headless turn; and
6. records what it found — outputs, scale, transforms, keyboard layout and
   capabilities — in
   `${XDG_STATE_HOME:-$HOME/.local/state}/waldo/environment.json`.

Every agent on `PATH` is installed and proved, even after another has
failed, and the installation fails if any of them fails, naming each one
and what went wrong. With none on `PATH`, the installer
[proves the MCP server itself](#without-a-supported-agent) in step 5.

A canonical installation ends by printing how to
[connect any other agent](../README.md#connecting-another-agent) that speaks
MCP, whether or not a supported one is present.

A successful installation records every supported agent under
`installation.agents` in the environment file: an agent that is not on
`PATH` as `{"present": false}`, and each proved agent with its version and
the summary of its proof turn. It also requires the binary checksum, the
source revision and working-tree status to have been obtained. Once
building has begun, a failure at any later step, a failed proof or a failed
metadata probe included, replaces the file with one that records the
installation as unavailable and names the step that failed; that file holds
no agent records. A refusal before building — an argument, a missing
command, no Niri session, an unsuitable setting or an unreadable
marketplace manifest — leaves the file as it was.

## The proof turn

Each agent's turn runs from an empty private directory and gets the same
request to Query and then Observe your live desktop, naming it in both
requests. The installer requires the transcript to show exactly one
Observe call with an image of the live desktop, no Act or Stop call, and
the completion marker `MCP_IMAGE_PROOF_OK`.

If an agent's proof is still running after five minutes, the installer
terminates the turn, allowing up to five seconds for it to shut down.
The installer names the agent that timed out and continues with the
remaining agents. If an agent command fails before the deadline, the
installer reports its exit status.

The profile records the live desktop's outputs and keyboard layout as
environment facts. It marks the Niri IPC and screencopy capabilities that
Query and Observe exercise as available. Other capabilities that Query
reports as available are marked as unexercised. Capabilities that Query
reports as unavailable keep the limitation Query returned. Use Query to
see what the controller currently offers.

A new agent session starts the plugin's `waldo-mcp` by absolute path with
the installation's runtime overrides. To query the controller from a
shell, use the command printed at the end of a successful canonical
installation. It includes the installed `waldo` path, the configuration
home and any explicit socket override. Add `--include-windows` to include
the live desktop's window list. A rehearsal stops its temporary controller
on exit.

Run `./install-local` again to upgrade after pulling new changes.
Marketplace updates preserve other plugins' entries and replace the manifest
atomically.

## Without a supported agent

Where none of the three is on `PATH`, the installer connects to `waldo-mcp`
as an MCP client. It starts the server with the command and environment
variables it then prints for your own agent, and passes nothing else but
`HOME` and `PATH`. So the check covers the connection you are about to set
up, up to your agent itself. It sends nothing to anyone.

The installer starts an empty private desktop, has the server Query it and
Observe one of its outputs, and ends it. The installation fails unless the
server returns a picture of that desktop.

Where the machine lacks something a private desktop needs, such as Xvfb, the
installer takes no picture. It has the server answer a Stop, which shows that
the server reaches the controller, and names what is missing. Where the
controller says it can run a private desktop and it does not start, the
installation fails with the controller's reason.

The environment file then has `plugin_loaded` and `mcp_image_delivery` false,
since no agent has loaded the plugin or been given a picture. It holds the
result of the check under `installation.server_proof`, with what was missing
in `limitation`. It marks the live desktop's screencopy as unexercised.
Where a supported agent was proved, `server_proof` is null.

No check shows that your agent passes a tool's pictures to its model. The
request the installer suggests for your first session does.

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
matching the candidate byte for byte, every file of its skills matching the
candidate's, and its MCP server connected.

### Codex CLI

The installer adds `waldo` from Codex's personal marketplace by default.
With a custom `WALDO_MARKETPLACE`, it registers that marketplace in Codex
first so later sessions can find it. The plugin
Codex installs must have the candidate's exact version, matching plugin and
MCP manifest bytes, and the candidate's skill files. The proof turn runs `codex exec` in a read-only
sandbox.

### Antigravity CLI

The installer installs the plugin with `agy plugin install`, which copies it
to `~/.gemini/config/plugins/waldo`, replacing an earlier copy. `agy plugin
list` must then show the candidate's exact version enabled, and the
installed manifest, MCP configuration and every skill file must match the
candidate.
The proof turn runs `agy -p` with its terminal sandboxed, Waldo's `query`
and `observe` tools allowed and `act` and `stop` denied; any other tool
asks for approval, which a headless turn cannot obtain. The CLI gives the
model a tool result's image in the turn, and its transcript records the
image only as a file saved beside the conversation. The turn passes only
where the Observe result names such a file and the file holds a PNG, and
the recorded summary counts these as `saved_png_images`.
That screenshot stays with the conversation, as any Antigravity CLI
session's images do.

## Rehearsal installs

Set `WALDO_INSTALL_ROOT` to a disposable directory to rehearse an installation
without touching your real one. A rehearsal installs into that tree, uses its
own controller socket, leaves the canonical service and your agents'
configuration alone, and removes its temporary controller on exit. The
private socket is used only when `WALDO_SOCKET_PATH` is not already set: a
value inherited from your environment is used as given, so unset it first if
it names your live controller's socket.

Each agent is proved without changing its real configuration. Claude Code
runs as you and loads the candidate plugin for the proof turn only, with
`claude --plugin-dir`. The Codex CLI and the Antigravity CLI run with the
rehearsal's own home directory (and, for Codex, its own Codex home), where
the plugin is installed and proved; your existing login for each is linked
in from `WALDO_CODEX_AUTH_SOURCE` and `WALDO_ANTIGRAVITY_AUTH_SOURCE` and the
links are removed on exit. A relative login path is resolved from the
installer's invocation directory.

Existing runtime and socket-parent directories that are separate from the
binary and plugin installation destinations keep their permissions. They
must belong to your user and have mode 0700; unsuitable ones are refused
before the service file is written. A directory shared with a binary
installation destination is made private by the binary installation stage,
so keep these paths separate. Cleanup removes only directories the
rehearsal created.
