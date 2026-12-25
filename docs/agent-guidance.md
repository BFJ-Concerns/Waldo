---
description: Giving Waldo's driving guidance to an agent that can neither load a skill nor read what an MCP server serves
---

# Guidance for driving agents

Most agents need nothing from this page. One that loads skills has the
`desktop-control` skill, and one that doesn't is told by Waldo's MCP server
where to read the same skill.
[Connecting another agent](connecting-another-agent.md) sets up either.

This page is for someone whose agent can do neither, and takes its
instructions in another form, such as one fixed prompt. The skill is the text to
give it.

## Where the text is

The skill is one file,
[`SKILL.md`](../plugins/waldo/skills/desktop-control/SKILL.md), in this
repository's `plugins/waldo/skills/desktop-control/`. The installer puts a copy of
that directory at
`~/.local/share/waldo/plugins/waldo/skills/desktop-control`, unless your
settings put it elsewhere, prints the path when it finishes, and brings the copy
up to date when you upgrade. Everything after the front matter, which is the part
between the two `---` lines, is the guidance.

It says how to work with Waldo's tools. How to call each one is said by the
tools themselves, in the descriptions the MCP server gives with its list of
tools, so your agent has to be shown those too.

## Giving it to your agent

1. Put the guidance from `SKILL.md` in your agent's prompt, whole. It is about
   a thousand words.
2. After you upgrade Waldo, copy it into the prompt again. It changes with what
   Waldo does.

If your agent's prompt has no room for the whole of it, keep its opening and the
sections *Which desktop*, *Permission* and *Opening programs*. They keep an agent
off what it may not use, and out of your way. Tell it the full path of the
installed file for the rest: any agent that drives Waldo can run shell commands,
since that is how it opens applications, and a shell command can read the file.

Keep the JSON examples as they are. Agents otherwise make up actions and fields
that Waldo doesn't have. `waldo schema` prints the full schema of every request
but the `permission` tool's, which the MCP server gives with its list of tools.
