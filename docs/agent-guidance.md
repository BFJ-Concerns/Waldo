---
description: Giving Waldo's driving guidance to an agent that can neither load a skill nor read what an MCP server serves
---

# Guidance for driving agents

Most agents need nothing from this page. One that loads skills has the
`desktop-control` skill, and one that doesn't is told by Waldo's MCP server
where to read the same skill.
[Connecting another agent](connecting-another-agent.md) sets up either.

This page is for someone whose agent can do neither, and takes its
instructions in another form, such as one fixed prompt. The skill's own files
are the text to give it. Nothing here repeats them.

## Where the text is

The skill is the directory `plugins/waldo/skills/desktop-control/` in this
repository. The installer puts a copy at
`~/.local/share/waldo/plugins/waldo/skills/desktop-control`, unless your
settings put it elsewhere, prints the path when it finishes, and brings the copy
up to date when you upgrade.

- [`SKILL.md`](../plugins/waldo/skills/desktop-control/SKILL.md) is what an
  agent needs in every session. Everything after the front matter, which is the
  part between the two `---` lines, is the guidance.
- [`references/`](../plugins/waldo/skills/desktop-control/references) holds one
  file for each thing an agent needs only at a particular moment, such as
  recovering from a refusal. `SKILL.md` names each file at the point where it
  applies.

## Giving it to your agent

1. Put the guidance from `SKILL.md` in your agent's prompt, whole.
2. `SKILL.md` names the other files by their path from the skill's directory,
   such as `references/text-entry.md`. Tell your agent the full path of the
   installed directory, so that it can read each file when it is sent there.
   Any agent that drives Waldo can run shell commands, since that is how it
   opens applications, and a shell command can read the file.
3. If you would rather have everything in the prompt, add the files after
   `SKILL.md`, each under its path, and say that this is where to look for them.
   Together they are several times as long as `SKILL.md`.
4. After you upgrade Waldo, copy `SKILL.md` into the prompt again, and the
   other files too if you put them there. They change with what Waldo does.

If your agent's prompt has no room for the whole of `SKILL.md`, keep its opening
and the sections *The operator's permission*, *Naming the desktop*, *Control
loop*, *Grounding rules* and *Applications you launch*. They keep an agent off
what it may not use, and from acting on a desktop that has changed. Send it to
the file for the rest.

Keep the JSON examples as they are. Agents otherwise make up actions and fields
that Waldo doesn't have. `waldo schema` prints the full schema of every request
but the `permission` tool's, which the MCP server gives with its list of tools.
