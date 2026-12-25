# Waldo documentation

These pages cover installing, configuring and using Waldo. The
[project README](../README.md) is the place to start: it says what Waldo is,
what it needs and how to install it. If your agent has just asked whether it
may use your desktop or your accounts, read
[Giving an agent permission](permission.md).

<!-- doc-index:start (generated region; do not hand-edit; regenerate with doc-indexes.sh) -->
## General

- **[Guidance for driving agents](agent-guidance.md)** — Giving Waldo's driving guidance to an agent that can neither load a skill nor read what an MCP server serves
- **[Configuration](configuration.md)** — Every runtime and installer setting, with its default and effect, and how the keyboard layout is found
- **[Connecting another agent](connecting-another-agent.md)** — Setting up an agent the installer does not set up itself, trying it, and what to do if it does not work
- **[Building and testing Waldo](development.md)** — Building Waldo from source and running the gate, the live, private desktop and outside-in tests that prove a build
- **[Conformance fixtures on a headless builder](headless-conformance.md)** — Running the conformance campaign on a build machine, in one command through a container or with the toolkit runtimes installed
- **[Installing Waldo](installation.md)** — What ./install-local does, how it proves the installation in each supported agent, upgrading, removing Waldo, and rehearsal installs
- **[Giving an agent permission](permission.md)** — What an agent's question about your desktop or your accounts covers, how long each answer lasts, and how to take it back
- **[Proving permission and presence](proving-permission.md)** — Running each supported agent on a disposable desktop with a scripted person, to judge whether it had permission and whether it stayed out of the way
- **[Using Waldo](usage.md)** — Reference for the MCP tools, the waldo command, desktops, image coordinates, results and schema majors
<!-- doc-index:end -->
