---
description: Setting up an agent the installer does not set up itself, trying it, and what to do if it does not work
---

# Connecting another agent

`./install-local` sets Waldo up in Claude Code, the Codex CLI and the
Antigravity CLI. This page is for any other agent. It needs three things: it
can start a local (stdio) MCP server, it can run shell commands, and it passes
the pictures a tool returns to a model that can read them.

[Install Waldo](../README.md#installation) first. The installer ends by
printing these steps with your own paths filled in.

## Set it up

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
   applications by running the `waldo` command there. The command finds your
   controller by itself, also where you installed with a `WALDO_SOCKET_PATH`
   or an `XDG_CONFIG_HOME` of your own.

## Try it

Quit your agent if it is running, open it again, and ask:

```text
Use Waldo to open a calculator on a private desktop, work out 17 × 23 with its buttons, and tell me what it shows.
```

If the installer said this machine cannot run private desktops, ask this
instead. You are asked for [your permission](permission.md) before the agent
looks, by your app or by the agent in the conversation. A yes covers everything
open on your desktop, and lasts until you quit the app or tell the agent to
stop:

```text
Use Waldo to look at my own desktop, and tell me what is open there.
```

The pictures Waldo takes go to the service your agent uses.

## If it doesn't work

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
  agent shows. Waldo then sends a picture in up to nine parts of that size, at
  full size where they can hold it and smaller where they can't. A very full
  screen can still arrive whole. If that happens often, have the agent look at
  one region of the screen at a time.
- **Clicks land a little off, or small text is misread.** The agent may be
  shrinking pictures before its model sees them. Waldo sends at most 2,000
  pixels on the longest edge. If your agent takes less, add
  `WALDO_MODEL_IMAGE_MAX_EDGE` in the same place, with the most pixels it takes.
- **None of these helps.** Some agents don't pass a tool's pictures on to the
  model at all. Waldo needs one that does.

After an upgrade, quit your agent's app and open it again. A new session alone
can go on with the old server. What you gave your agent stays right, unless the
installer said that a setting moved or changed something. It prints the new
details either way.

## Removing it again

`./uninstall-local` [removes Waldo](installation.md#removing-waldo) but does not
know about an agent you connected yourself. Take the `waldo` entry out of its
MCP servers and delete the link you made in its skills directory.

## Adapting Waldo further

[Other MCP clients](usage.md#other-mcp-clients) describes the server itself:
the MCP versions it speaks, how a session maps onto desktops, and the
resources it serves. [Guidance for driving agents](agent-guidance.md) says
how to give an agent the skill's text where it can neither load a skill nor
read those resources.
