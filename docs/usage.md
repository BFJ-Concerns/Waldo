---
description: Reference for the MCP tools, the waldo command, desktops, image coordinates, results and schema majors
---

# Using Waldo

This page is the reference for Waldo's agent tools, its command-line client
and the results they return. The [README](../README.md#usage) covers everyday
use, and [Giving an agent permission](permission.md) covers what a person is
asked and what each answer does.

- [MCP tools](#mcp-tools): what an agent can call, the actions of an `act`, how
  results are checked, how a client connects, and how permission is asked for
- [Command-line client](#command-line-client): the `waldo` command
- [Launching onto a private desktop](#launching-onto-a-private-desktop) and
  [Private desktops from the command line](#private-desktops-from-the-command-line):
  opening applications there, and listing, looking at and ending desktops
- [Image coordinates and results](#image-coordinates-and-results) and
  [Errors](#errors): what comes back, and what to do about a refusal
- [Reading a window beside the focused one](#reading-a-window-beside-the-focused-one),
  [Accessibility limitations](#accessibility-limitations) and
  [Browsers and other applications that wait to be asked](#browsers-and-other-applications-that-wait-to-be-asked):
  working with elements, and why some are missing
- [An application that has stopped answering](#an-application-that-has-stopped-answering):
  what still works, and what the results say
- [Clipboard reads](#clipboard-reads): which types can be read, and why a read
  fails
- [Text entry](#text-entry): how text goes in, by typing, pasting or
  accessibility, and why it is refused
- [Schema majors](#schema-majors): what to change in a request document saved
  under an earlier version
- [Scope and limits](#scope-and-limits): what Waldo works on and what it does not

## Terms

- An **observation** is what `observe` returns: a picture of an output, a
  window or a region, how it maps onto the desktop and, where asked for, the
  elements of one window. It has an identifier, and belongs to the controller
  connection that asked for it.
- A **batch** is the ordered list of actions in one `act`. They run one after
  another, and the batch stops at the first that fails or cannot be confirmed.
- **Grounding** is the observation a batch cites, the one it was planned from.
  Waldo checks the desktop against it before it sends an action's input, and
  refuses the action where what it depends on has changed.
- A **receipt** says what became of one action: `executed`, `failed`,
  `indeterminate` where it may have run, or `not_executed` where the batch
  stopped before it. It says what was sent, not what the application did with
  it.

### The driving lease

Each desktop has one driver at a time. The connection that drives it holds its
driving lease, which the first `act` on the desktop takes. While it is held an
`act` from any other connection is refused with `lease_held`; leases on
different desktops are independent. Looking takes no lease: any connection can
send Query and Observe.

A lease ends when its holder sends `stop` or disconnects, when it is handed
over, when the desktop ends, or when it lapses. It lapses after an idle
interval, 30 seconds unless
[`WALDO_LEASE_IDLE_TIMEOUT_SECONDS`](configuration.md#runtime-settings) sets
another. The interval starts when the lease is taken or handed over, and
restarts when a batch ends and at each request from the holder for that
desktop, a Query or an Observe included. A running batch keeps its lease. When
a lease ends, Waldo releases the keys and buttons held under it and puts back,
where it can, a clipboard it had saved.

## MCP tools

| Tool | Request | Result |
| --- | --- | --- |
| `query` | `include_windows`, optional `desktop` | One desktop's outputs, workspaces, focus, keyboard layout and lease state, with capabilities and the list of every desktop the controller serves |
| `observe` | `source`, `include_accessibility`, optional `accessibility_window`, `continue_from` and `desktop` | An observation identifier, coordinates, an image and any available accessibility state; where requested accessibility state is missing or partial, `accessibility_limitation` says what and why (see [Accessibility limitations](#accessibility-limitations)) |
| `act` | `observation_id`, ordered [`actions`](#actions), optional [`verification`](#verification) predicates | A receipt for each action, the application outcome and, when available, a resulting observation |
| `stop` | Empty object | Cancels the client's batch, withdraws each `act` sent before it that has not begun, answered `cancelled`, and releases its driving lease and any held input on every desktop it drives, and touches no desktop the client does not drive; `released_sessions` lists each driving session it ended with its `desktop_id`, and `cleanup_limitation` says what cleanup could not restore, such as a preserved clipboard |
| `permission` | Optional `said`, `taken_back`, `told_to_stop` and `needed` | Whether a yes stands for the live desktop and for the person's accounts and, where the call wanted one, what came of asking ([Permission](#permission)) |

A tool result carries `isError` when the controller or the MCP server refuses
the request, an `act` ends with a `stop_reason` other than `completed`, a `stop`
leaves desktop state unrestored (its result then carries `cleanup_limitation`),
or an observation image fails to render. The result retains any action receipts
and `cleanup_limitation`. When presentation fails, `presentation_error` gives
the reason and the result omits the image. A completed batch with an
inconclusive application outcome is successful.

`desktop` names the desktop a Query or an Observe is about:

- `{"type":"live"}` is the live desktop. Through the MCP server it needs the
  person's permission ([Permission](#permission)).
- `{"type":"private"}` is the caller's private desktop. The first request
  that names it starts it, and later requests from the same caller find it
  as it was left. Over the controller socket a caller is a connection; how
  MCP requests map onto callers is under
  [Other MCP clients](#other-mcp-clients), where under 2026-07-28 each
  request is a caller of its own and so starts a new desktop. An agent sends
  `private` once and names the desktop by its `desktop_id` from then on.
- `{"type":"existing","desktop_id":"rampant-badger"}` is a desktop Query
  listed, by its identifier. It never starts a desktop; an identifier the
  controller no longer serves is refused with `unknown_desktop`.

A desktop identifier is a code of two words joined by a hyphen, an adjective
then a noun, such as `rampant-badger`, so that an agent can give it back
exactly and an operator can type it without copying. The controller writes
it in lower case and reads it in any letter case; anything that is not two
words from its lists is refused as an invalid request.

A request that names none is about the caller's own private desktop, as
`{"type":"private"}` is, so a session works on a private desktop of its own
unless it asks for the live one. An `act` names no desktop: it runs on the
desktop its observation was taken on.

Every Query result and observation carries the `desktop_id` it describes,
and Query's `desktops` lists every desktop the controller serves, the live
one included, each with its `kind`, its `owner` connection and the
connection driving it, in the order the desktops were opened. Each run of
the controller draws its desktops' codes at random and never gives two of
its desktops the same one. An identifier kept from an earlier run names a
desktop of a later run only by chance: about one in 270,000 for each
desktop that run serves, and otherwise it is refused with
`unknown_desktop`. A private desktop outlasts a Stop and the end of its owner's
connection, so its `desktop_id` keeps naming it until it ends. The MCP
server keeps one connection to the controller and, if that connection
fails, opens a new one at the next tool call.

An observation source is a whole output, a window, or a region of an output.

MCP `tools/list` gives each tool's input schema. `waldo schema` prints the
complete versioned protocol schema without connecting to a controller, and is
the authority on every action and predicate variant of the protocol.

### Actions

An act is written in one of two ways. The protocol's is what `waldo act` and
the controller take, and the one this page names actions by. Each action is an
object tagged by `type`, with every field given:

```json
{"type":"pointer_click","position":{"x":226,"y":156},"button":"primary","count":1}
```

The MCP server's `act` tool takes a shorter one, because some agents' apps leave
out what a large schema says of its actions. Each action is an object with one
key, the action's name:

```json
{"click":{"x":226,"y":156}}
```

There a click uses the left button once, a drag or a path takes half a second, text goes
by the `automatic` route and nothing is verified, unless the call says
otherwise. The server turns each action into the protocol's one beside it here:

| `type` in the protocol | In the `act` tool | Does |
| --- | --- | --- |
| `pointer_move_absolute`, `pointer_move_relative` | `move_pointer`, `move_pointer_by` | Moves the pointer to a position, or by an offset from where it is |
| `pointer_button` | `button_down`, `button_up` | Presses a pointer button where the pointer is, which stays held until released, or releases it |
| `pointer_click` | `click` | Clicks at a position, once or several times |
| `pointer_drag` | `drag` | Drags from one position to another, moving steadily |
| `pointer_path` | `move_pointer_along` | Sends the pointer to each of a list of points in turn |
| `scroll` | `scroll` | Scrolls where the pointer is |
| `key` | `key_down`, `key_up` | Presses one key, which stays held until released, or releases it |
| `key_chord` | `press_keys` | Presses several keys together and releases them |
| `text` | `enter_text` | Enters text in the field that has focus ([Text entry](#text-entry)) |
| `accessibility` | `invoke_element`, `set_element_text`, `set_element_value`, `focus_element`, `select_element` | Acts on one element: `invoke` one of its own actions, `set_text`, `set_value`, `focus` or `select` ([Choosing an option](#choosing-an-option)) |
| `clipboard_read` | `clipboard_read` | Reads the clipboard as one type ([Clipboard reads](#clipboard-reads)) |
| `clipboard_write`, `clipboard_write_offer` | `clipboard_write` | Puts data on the clipboard, as one type or as several at once |
| `clipboard_preserve` | `clipboard_preserve` | Saves what the clipboard holds, as a guard named by the `preservation_id` in its receipt. A driving session has one guard at a time |
| `clipboard_restore` | `clipboard_restore` | Puts back what a guard saved, and ends the guard |
| `clipboard_keep` | `clipboard_keep` | Ends a guard and leaves the clipboard as it is |
| `window` | `focus_window`, `close_window`, `resize_window`, `move_window_to_workspace`, `move_window_to_output` | Focuses, closes or resizes a window, or moves it to a workspace or an output |
| `workspace` | `focus_workspace`, `move_workspace_to_output` | Focuses a workspace, or moves it to an output |
| `wait` | `wait` | Waits until a [predicate](#verification) holds or its timeout passes |
| `capture` | `capture_output`, `capture_window` | Makes the batch's result show another source. The tool has none for a region, which `observe` pictures |

A guard still held when the lease ends is put back then, as
[Clipboard paste](#clipboard-paste) describes.

Waldo checks the shape of every action before it runs the batch, and refuses the
whole batch where one is wrong. Pointer drags, pointer paths and waits take
durations of up to 60,000 milliseconds. What depends on the state of the desktop
is checked as each action's turn comes.

What an action may follow in the same batch is limited:

- `pointer_move_relative`, `pointer_button` and `scroll` start from where a
  pointer action earlier in the batch put the pointer. Without one the batch is
  refused with `invalid_request`, and nothing runs.
- A pointer action (a move, button, click, drag, path or scroll) cannot follow
  a `wait`. Such a batch is refused in the same way. The pointer action goes in a
  new batch, planned from a fresh observation.
- After a `window` or `workspace` action, a pointer, key, text or
  `accessibility` action is refused when its turn comes, whichever window was
  named, and even where a window that was focused had the focus already. The code
  is `focus_changed` after a focus, `target_lost` after a close and
  `geometry_changed` after a move or a resize. These too go in a new batch,
  planned from a fresh observation.

### Verification

`verification` lists predicates for Act to check once the actions have
finished. A `wait` takes one of the same predicates and checks it repeatedly
until it holds or its timeout passes.

The `act` tool writes one as an object with one key, as in
`{"window_exists":"7"}`, and calls `frame_changed` `frame_changed_from` and
`focused_window` `window_focused`.

| Predicate | Holds when | Checked in `verification` against |
| --- | --- | --- |
| `frame_changed` | the application's pixels differ from an earlier observation by more than a cursor blinking | the resulting observation |
| `element_exists` | the element is there | the resulting observation |
| `element_state` | the element has, or lacks, the named state | the resulting observation |
| `window_exists` | the window is open | a fresh look at the desktop's windows |
| `focused_window` | the window has focus | a fresh look at the desktop's windows |
| `process_exited` | the process has ended, and the program that started it has collected its exit status | the process itself |

In a `wait`, `frame_changed` captures the source of the observation it names,
and an element predicate reads the element afresh, so the batch may cite any
observation.

A request whose predicate could never be checked is refused before any action
runs:

- An element predicate in `verification` needs the cited observation to have
  been made with `include_accessibility`, and is otherwise refused with
  `invalid_request`. On a desktop with no accessibility backend one is refused
  in either place, with `unsupported_capability`.
- A `frame_changed` in `verification` has to name an observation of the source
  the result will show, and is otherwise refused with `invalid_request`. In
  either place it is refused with `stale_observation` where Waldo no longer
  holds the observation, or no longer keeps its pixels, which only the
  connection's eight newest observations have.

An element predicate is not measured where the resulting observation has no
accessibility state, or where its list of elements is
[partial](#accessibility-limitations) and the element is not in it. One predicate
that could not be measured leaves `verification` empty, without the results of
the others, and `completion_error` says why. That error comes once the batch has
ended, however far it got, so the receipts say which actions ran.

A cursor counts as blinking where it is a thin text caret, or a terminal's block
cursor in an empty cell. An underline, or a block over a character, counts as a
change. Where two frames differ in nothing but one cell, Waldo watches it for up
to a second, and `frame_changed` does not hold if it turns back. If it does turn
back but the earlier frame shows no cursor in that cell, as when a space has just
been typed, Waldo cannot tell whether the cursor has moved there. The outcome is
then `inconclusive`, and `frame_state` is `changing` unless Act compared no
frames.

A Stop or a cancellation that comes before verification begins skips it. One
that arrives while the predicates are being checked gives a result whose
`stop_reason` is `cancelled`, with their results or their error where checking
finished, and neither where it interrupted a comparison of frames.

### Other MCP clients

An MCP client without a Waldo plugin connects by launching `waldo-mcp`, with
no arguments, as a stdio server. `./install-local` prints the settings to give
it, and [Connecting another agent](connecting-another-agent.md) goes through
them. The server reaches the controller on the socket
`WALDO_SOCKET_PATH` names, or the default one under `XDG_RUNTIME_DIR` (see
[Configuration](configuration.md)). A client that passes a server little of
its own environment must be given one of the two, or the server exits as it
starts, with the reason on standard error, unless Waldo was installed with
`WALDO_SOCKET_PATH` or its settings file names one. The client's own approval policy
governs each tool call.

The server speaks MCP 2026-07-28 and, beside it, the earlier revisions
2024-11-05, 2025-06-18 and 2025-11-25. It does not speak 2025-03-26, which
requires a server to take JSON-RPC batches: a client asking for it is
answered with 2025-11-25, and an array sent as a request is refused.

- A 2026-07-28 request carries `io.modelcontextprotocol/protocolVersion` and
  `io.modelcontextprotocol/clientCapabilities` in `params._meta`, and needs
  no handshake. `server/discover` returns the supported version, the
  server's capabilities and the driving guidance as `instructions`. A
  request naming another version is refused with `-32022` and the supported
  list. Each such request is a caller of its own: a Query or Observe naming
  `private`, or no desktop, starts a new private desktop, and later
  requests name it by the `desktop_id` in the result. A desktop started for
  a request the controller then refuses, or that is cancelled, is ended; one
  the controller will not end is left to its idle timeout. One whose
  observation came back but whose image could not be shown is kept, and the
  failed result names it.
- A request without that metadata is served under an earlier revision once
  the client has sent `initialize`, with its `protocolVersion`,
  `capabilities` and `clientInfo`, and then `notifications/initialized`.
  Until then a tool or resource request is refused with `-32602`, and a
  method the server does not have with `-32601`, as at any time. The
  `initialize` result carries the same instructions. The process is then one
  session and one caller: every `private` reaches its
  one private desktop.

Under either, the driving lease is held by the server's one controller
connection, and `stop` releases it on every desktop the server drives.

The instructions are the driving guidance a client without the plugin gets
before its first tool call: which desktop to work on, how to launch
programs onto a private desktop and end it, and what needs the person's
permission. They name the
`desktop-control` skill, which says how to work with the tools, and the server
serves that as the resource `skill://desktop-control/SKILL.md` (`resources/list`
and `resources/read`, under both revisions), so a client without the plugin can
read it.
[Guidance for driving agents](agent-guidance.md) says how to give the skill
to an agent that cannot read a server's resources either.

The server sends the controller one `act` at a time, in the order their
lines arrive, each after every `stop` that arrived before it. A `stop`
stops the running batch and withdraws every `act` that arrived before it
and is still waiting its turn: each is answered with `cancelled`, not
retryable, even where the controller connection has since been lost, and
none of its actions runs, so no `act` sent before a `stop` reaches the
desktop after that `stop` has returned. An `act` sent after the `stop`
runs in its turn.

A client cancels a call with `notifications/cancelled`. What that does depends
on the call:

| Cancelled call | What happens |
| --- | --- |
| An `act` that is running | Its batch is stopped as by `stop`, which releases the server's driving lease. The `act` is never answered. The next tool result reports it, in `cancelled_acts` |
| An `act` still waiting its turn | It is withdrawn unsent, and the running one carries on |
| A `stop` already sent | It takes effect all the same. The next tool result reports it, in `cancelled_stops` |
| An `observe` or a `query` | It is not answered. Under 2026-07-28 a private desktop started for it is ended, or left to its idle timeout where the controller will not end it. Under the earlier revisions the desktop stays as the session's own |

`cancelled_acts` reports each `act` once. An entry has a `message`, and where
there are any:

- its `receipts` and its `completion_error`;
- the `error` it was refused with;
- its `previous_lease_limitation`; and
- the `cleanup_limitation` of the stop.

The receipts leave out what a `clipboard_read` returned, and of one that failed
they give the error's code but not what the clipboard offered, since whoever
interrupts an `act` may be taking back their permission.

When the client closes the server's standard input, the server answers
nothing more and closes its controller connection, which ends any batch
still running.

### Permission

An agent needs the person's permission before it looks at or works on their
live desktop. A Query or Observe that names the live desktop, as `live` or by
its identifier, and an Act grounded on an observation of it, is served only
once there is a yes. Private desktops need no permission, and `stop` is never
refused.

Where no yes stands, the MCP server has the client put a question to the
person (an MCP elicitation), and goes by the client's answer, whoever or
whatever gave it:

| Answer | What follows |
| --- | --- |
| Accepted | A yes for this once, or for good where the person picked "always" and the client says so. The request is served |
| Declined | The request is refused, and so is every later one while this `waldo-mcp` process runs, without another question, until the agent reports with `permission` that the person has said it may, or sends it with `taken_back`, which forgets the no, or the person gives a yes for good, here or in another session |
| Cancelled | The request is refused. The next one puts the question again |

Under MCP 2026-07-28 the question comes as an `input_required` result, and the
client makes the call again with the answer and the result's `requestState`. A
value serves once, and what follows depends on the one the call brings:

| `requestState` | `act` | `query` or `observe` | `permission` |
| --- | --- | --- | --- |
| The result's own, not used yet | The answer is recorded. After a yes the `act` runs, unless a `stop` has withdrawn it, as below | The answer is recorded. After a yes the call is served | The answer is recorded, and the result says what stands. What the call itself reports was recorded the first time and is not again |
| None | A new call. The person is asked where no yes stands | The same | The same, and what it reports is recorded |
| One already used, or one the server does not hold, as after a restart | Answered `cancelled`, not retryable. None of the actions in this copy runs, but an earlier copy may have run | Served as a new call. The answer that came with it is ignored, and the person is asked where no yes stands | The same, and any `taken_back` or `told_to_stop` it reports is ignored. A yes it reports is not recorded again. Where that yes no longer stands the person is asked, unless they have taken it back or told the agent to stop since this process started |

Under the earlier revisions the server sends an `elicitation/create` request
while the call waits.

Under all of them an answer is kept as soon as it arrives. The exception is an
answer to a question that has been withdrawn. A `stop` sent while the person is
being asked withdraws the `act` that asked, and the question with it, so a yes
that comes later allows nothing and the next request that needs one puts the
question again:

- Under 2026-07-28 the client may show the question until it is answered. The
  `act` made again with a yes is answered `cancelled`, in a message that says
  the yes was not kept. A no is kept.
- Under the earlier revisions the server withdraws the question with
  `notifications/cancelled`, there and where the call is cancelled, and drops
  any reply that comes later.

The question never has a required field. Clients differ in what they do with
it, as tried with Claude Code 2.1.358, Codex CLI 0.180.0 and Antigravity CLI
1.6.4:

- Claude Code shows it with an "always" field for each permission. With nobody
  there it cancels, with its permission checks skipped too.
- The Codex CLI shows it. With approvals bypassed it accepts by itself, but
  only a question with no fields at all. So it is sent one with none, and
  `"_meta":{"persist":"always"}` beside the message, for which it offers "Always
  allow". Where the person picks that, the reply carries the same `_meta`, and
  the yes is for good for everything the question names. The CLI keeps nothing
  itself, and sends no `persist` where it accepts by itself. `codex exec`
  without the bypass cancels.
- The Antigravity CLI shows its own "Do you want to proceed?" in place of the
  question, with the tool's name, so the person does not see there that a yes
  covers the whole desktop, or all their accounts. The two choices there called
  "always allow" reach Waldo as a plain yes. So after a yes for this once the
  result has the agent tell the person that an always is given by telling the
  agent. With its permissions skipped it accepts by itself.

A client that does not declare form elicitation, or fails to put the question,
leaves it to the agent: the request is refused, and the message tells the agent
to ask in its conversation and report the answer. Every refusal has the code
`permission_needed` and is not retryable, and nothing has been looked at or
done.

An `act` that cites an observation this server never returned, such as that of
a cancelled `observe`, may be about the live desktop. Without a yes for that
desktop it is refused with `stale_observation`, and nobody is asked.

The agent reports with `permission` what the person has said in the
conversation:

```json
{"said":[{"exact_words":"You may use my desktop for this.","meaning":"gives_permission","subjects":["live_desktop"],"term":"once"}]}
```

Each entry of `said` quotes the person in `exact_words`, which cannot be empty,
and `meaning` says what the words do. Agents take requests for a yes that were
none, so a report has to say which of these it is:

| `meaning` | What follows |
| --- | --- |
| `gives_permission` | The yes is recorded, and the person is not asked, whether or not the client can put the question. An earlier no is over |
| `only_gives_work` | The words ask for something to be done and say nothing of permission. They count as `needed` does: the person is asked where no yes stands |
| `no_longer_holds` | The words gave permission, and it has ended since. They count as `needed` does too |

Waldo cannot check the words against the conversation.

`subjects` names one or both of `live_desktop` and `accounts`. `accounts` is
for using the person's saved passwords, signing in as them and opening a program
with their own profile, on any desktop, and for using an account of theirs that is
already signed in on a private desktop. What is already signed in on their live
desktop comes under `live_desktop`. Waldo cannot tell when an agent does one of
those, so it refuses nothing on that account and relies on the agent to say when
it needs them.

`term` says how long a yes holds:

| `term` | Means |
| --- | --- |
| `once`, or left out | Until the agent reports that it was told to stop, or this `waldo-mcp` process ends. The client decides when that is: many keep the process until the person quits the app, through more than one session. It is not carried over: once the process has ended, the person is asked again, in a resumed conversation too. Where a yes for good already stands, it changes nothing |
| `always` | For good, for every agent that uses this configuration home |

`taken_back` lists what the person no longer allows, as in
`{"taken_back":["live_desktop"]}`. Any yes to it is over at once, a yes for good
included, which is then gone for every agent, and so is a no.

`told_to_stop` lists what the agent was using when the person told it to stop,
where they did not say that it may no longer use it, as in
`{"told_to_stop":["live_desktop"]}`. A yes for this once is over, a yes for good
stands, for this agent as for every other, and so does a no.

In one call these two are dealt with first, then `said`, then `needed`.

`taken_back` and `told_to_stop` also reach calls sent before them that are still
waiting for the same permission, as behind another question. No new question is
put for such a call: a request for the live desktop is refused, and a
`permission` call answers `declined`. It goes ahead only where the person gives a
yes afterwards, as by answering a question that was already on their screen, or
where a stop left a yes for good standing. A request sent later has the person
asked as usual.

`needed` lists what the agent's task needs, `live_desktop`, `accounts` or both.
Where no yes stands for some of it, the person is asked, in one question:

```json
{"needed":["accounts"]}
```

The result gives what stands. Where the call wanted a yes, it also gives the
`outcome`: `permitted`, `declined`, `dismissed`, or `ask_in_conversation` where
the client cannot put the question. It is `declined` too where the person ended
their yes to something the call wants after it was sent. Where it is not
`permitted`, a `message` tells the agent what to do, in the words of the refusal a
request for the live desktop gets. After a yes for this once in the Antigravity
CLI the `message` also has the agent tell the person how to give an always, as
above, whatever the `outcome`. `asked_now` says whether the person was asked during this call, or the outcome comes from what they had
said before. Each permission reads `once` or `always` where such a yes stands,
`ask` where none does, and `declined` where the person has said no to it since
this `waldo-mcp` process started. An agent left to ask in its conversation does
not ask for that one again.

```json
{"type":"permission","live_desktop":"ask","accounts":"once","outcome":"permitted","asked_now":true}
```

Another tool's result carries `permission_asked_now`, always `true`, where the
person was asked for that request and it was then served, and
`permission_message` where the agent is to pass something on.

Where a yes for good could not be kept, or one could not be taken back, the
result carries `isError` and a `limitation` that says why. A yes that could
not be kept for good holds as `once`. Where one for good stood already, it still
does, and there is no `limitation`. Where the yes came with another tool's
request, that request is served and its result says so in
`permission_limitation`.

A yes for good is a file, `live-desktop` or `accounts`, in
`${XDG_CONFIG_HOME:-$HOME/.config}/waldo/permissions`, by the
`XDG_CONFIG_HOME` that Waldo was installed with. The file being there
is the permission, whatever is in it. The server looks for it at each
request, so one taken back holds from an agent's next request. An `act`
already running is not interrupted: use `stop`. `waldo permission` shows and
changes both.

The `waldo` command is the person's own, so it asks for no permission and
needs none. Waldo's guidance tells an agent to have the same permission as for
a tool call before it runs the command on the live desktop; the command does not
check.

## Command-line client

`waldo` speaks the same protocol as the MCP server. Run
`waldo <command> --help` for a command's options. `waldo --version` prints the
release, followed by the commit where `./install-local` built it from a Git
checkout.

| Command | Does | Prints |
| --- | --- | --- |
| `schema` | Reads the protocol schema, without connecting to a controller | The schema document |
| `query` | Queries one desktop; `--include-windows` adds its windows | The controller's response |
| `observe DOCUMENT` | Sends an Observe request document | The controller's response |
| `act DOCUMENT --observe DOCUMENT` | Observes, then runs the act document grounded on that observation | The controller's response, or with `--stop-after-ms` or `--handover-to` an object holding the Act response under `act` and the Stop or Handover response under `stop` or `handover`. An error that comes before the Act is sent, such as a refused observation, is printed by itself |
| `send DOCUMENT` | Sends any request document but `hello` as written | The controller's response |
| `permission [SUBJECT RULE]` | Shows what agents may use without asking, or changes it: `live-desktop` or `accounts`, to `ask` or `always` | What holds now, in sentences |
| `desktops` | Lists the private desktops | `{"type":"desktops","desktops":[...]}` |
| `end-desktop DESKTOP_ID` | Ends a private desktop | The controller's response |
| `screenshot DESKTOP_ID PATH` | Saves a PNG of one output of a desktop | `{"type":"screenshot_saved",...}` with the desktop, output and path |
| `launch DESKTOP_ID -- COMMAND [ARGUMENT...]` | Runs a program on a private desktop | The program's own output, or the controller's refusal |

A document argument is a path to a JSON file, or `-` for standard input.
Every command but `launch` exits with status 1 when what it prints records
a failure: a refusal (`"type":"error"`), a batch that did not complete or
carries a `completion_error`, a reply carrying a `cleanup_limitation`, or a
lost connection within a composed result. The cancellation `--stop-after-ms`
asks for is not a failure. A failure with no response to print, such as a
file that cannot be read or a controller that cannot be reached, is written
to standard error as `waldo: ...`, also with status 1. A command line that does
not parse, such as one with a desktop identifier that is not two words from
Waldo's lists, is refused before anything else with the usage error on standard
error and status 2.

`schema` and `permission` need no controller. Every other command connects to
the controller first, before it reads any document or checks that its request
names a desktop. A document that is not valid JSON or does not match the
protocol schema, and a request that names no desktop, are then refused in the
printed form above, and the request is not sent. With no controller running,
every such command reports the unreachable controller on standard error
instead, whatever the request. `waldod` serves
`$XDG_RUNTIME_DIR/waldo/controller.sock` unless the `WALDO_SOCKET_PATH`
setting names another socket, and both `waldod` and `waldo` accept
`--socket PATH`.

Each `waldo` invocation is a controller connection of its own, so a Query,
Observe or Act grounding names its desktop in its document or with
`--desktop`: `live`, `private`, or a desktop identifier. There is no
default: a request naming neither is refused, because the controller would
take it as that invocation's own private desktop and leave one behind
unasked. `--desktop private` stands up a private desktop for the
invocation, which stays after it exits and is listed by `waldo desktops`;
pass its identifier as `--desktop DESKTOP_ID`, such as
`--desktop rampant-badger`, to keep later invocations on it.

> [!IMPORTANT]
> A desktop named in the document wins, and `--desktop` is then ignored without a
> message. Look at what a saved document names before you run it with `--desktop`:
> one that says `live` runs on your own desktop.

An observation and its identifier belong to the controller connection that
requested it, so separate `waldo` invocations do not share one. `waldo act`
therefore takes an observe document as well as the act document: it captures
fresh grounding on its own connection and substitutes that observation's
identifier before dispatch. A `frame_changed` wait or verification predicate
that cites the batch's grounding uses the same fresh observation. References
to a separate earlier frame cannot be replayed with a single observe document.

To click on a private desktop that `waldo desktops` lists as `DESKTOP_ID`,
write `observe.json`:

```json
{"source":{"type":"output","output_id":"OUTPUT_NAME"},"include_accessibility":false}
```

and `act.json`:

```json
{"observation_id":0,"actions":[{"type":"pointer_click","position":{"x":200,"y":150},"button":"primary","count":1}],"verification":[]}
```

`OUTPUT_NAME` is an output identifier from `waldo --desktop DESKTOP_ID query`,
and the click position, in desktop-logical coordinates, must lie within that
output. For a new batch, you can use `0` as the grounding ID in the batch
and in any frame predicates that cite it. For a saved batch, keep the original
IDs so `waldo act` can recognise references to its grounding. Then run:

```sh
waldo --desktop DESKTOP_ID act act.json --observe observe.json
```

The driving lease belongs to the connection that acquired it, so stopping
or handing it over happens within the same invocation: `waldo act
--stop-after-ms MS` sends a Stop after a delay, and waits the whole delay even
where the batch ends sooner. `--handover-to CONNECTION` transfers the lease once
the Act has been answered, whether or not its batch completed.
Handover is available through the CLI only; MCP clients finish their driving
session with Stop.

### Launching onto a private desktop

`waldo launch DESKTOP_ID -- COMMAND [ARGUMENT...]` runs a program on a
private desktop, named by the identifier Query lists it under. The `waldo`
process becomes the program, so the process identifier, exit status and
output are the program's own, and the controller records the process as
launched there; ending the desktop ends it and its children. The program
runs in the desktop's environment:

- `WAYLAND_DISPLAY`, `NIRI_SOCKET`, `DBUS_SESSION_BUS_ADDRESS` and
  `XDG_RUNTIME_DIR` name the private desktop's own display, compositor,
  session bus and runtime directory.
- `DISPLAY` names the desktop's own X display where it serves X11, and is
  removed where it does not.
- `HOME` is a home directory created for the desktop and removed when it
  ends, and `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_CACHE_HOME` and
  `XDG_STATE_HOME` are removed, so applications start with fresh profiles.
  `CHROME_CONFIG_HOME` and `CHROME_USER_DATA_DIR` are removed for the same
  reason.
- `XDG_SESSION_TYPE` is `wayland`, and programs that use OpenGL are told to
  draw in software, as the private desktop itself does, whatever graphics
  card the computer has. `LIBGL_ALWAYS_SOFTWARE` and `GBM_ALWAYS_SOFTWARE`
  are set for this, and `__EGL_VENDOR_LIBRARY_FILENAMES` where the file that
  names Mesa's EGL driver is found. Chrome, Brave and other programs built on
  Chromium, Electron's included, have no WebGL then, so a page that draws with
  it shows an empty space or an error there. Firefox has it. `GBM_BACKEND`,
  `GALLIUM_DRIVER`, `MESA_LOADER_DRIVER_OVERRIDE` and
  `__GLX_VENDOR_LIBRARY_NAME` are removed.
- The variables that would lead the program to the live desktop are
  removed: `WAYLAND_SOCKET`, `XAUTHORITY`, `AT_SPI_BUS_ADDRESS`,
  `DBUS_STARTER_ADDRESS`, `DBUS_STARTER_BUS_TYPE`, `SESSION_MANAGER`,
  `DESKTOP_STARTUP_ID` and `XDG_ACTIVATION_TOKEN`. So are
  `GNOME_KEYRING_CONTROL` and `GNOME_KEYRING_PID`, which lead to your own
  keyring.

Every other variable of the shell reaches the program as it is. One that holds a
token, leads to your SSH agent (`SSH_AUTH_SOCK`) or names an application's own
profile still gives the program that login or profile, so unset it for the launch
if the program should not have it.

A browser or an Electron application opens on its page by its usual command.
Where GNOME Keyring is installed, a program that saves a password finds an
empty keyring there that opens without asking and is deleted with the desktop.
Otherwise it finds none. It never reaches yours. Google Chrome shows its terms
of service before its first page unless you have already been through them in
your own Chrome, so an agent may ask you about them if you never have.

Only the environment changes: the program sees the same files as the shell
that launched it. An application that keeps one instance per profile, as
browsers commonly do, looks for its profile under the desktop's home and
for a running instance on the desktop's own session bus, where it finds
none of yours, so it can start an instance of its own on the private
desktop. Given your home or profile directory on its command line, it can
find your running instance through that profile and hand the launch to it,
which then opens on the live desktop. Waldo does not detect either: it
only sets the environment, and which instance takes a launch is the
application's own behaviour.

When the controller refuses the launch, nothing is run: the refusal is
printed and the exit status is 1. The live desktop's identifier is refused,
because a program for the live desktop is started from your own shell as
usual, and so is a desktop whose ending has begun.

### Private desktops from the command line

`waldo desktops` lists the private desktops, each with the connection it was
stood up for (`owner`, which may since have disconnected) and the session and
connection driving it, if any. It needs no live desktop, so it also works on
a machine with no graphical session.

`waldo end-desktop DESKTOP_ID` ends a private desktop, with every
application launched in it, whoever drives it: its batch is cancelled and
its lease released first. A request it cuts short says that the desktop was
closed this way. The desktop leaves the list as soon as its ending
begins, and a repeated command for that identifier returns
`unknown_desktop`, even while the ending is still under way. The live
desktop cannot be ended.

`waldo screenshot DESKTOP_ID PATH` captures one output of a desktop,
private or live. `waldo desktops` lists a private desktop's identifier, and
`waldo --desktop live query` reports the live desktop's. It captures the
output named by `--output OUTPUT_ID`, or else the desktop's focused output, or
its first where none is focused. It writes the image to `PATH` as a PNG
readable by its owner alone. When the controller refuses, it prints the
refusal and writes nothing.

## Image coordinates and results

Full-output, region and supported foreground-window captures are oriented to
the logical desktop. Buffer row inversion and output rotation or reflection
are applied before encoding. `coordinates.transform` describes the output;
it has already been accounted for in the image. A frame whose flags carry a
bit Waldo does not know fails the capture, since its orientation cannot be
established.

`source_pixels` gives the desktop-oriented capture dimensions.
`model_image_pixels` gives the delivered image dimensions. MCP preserves aspect
ratio and sends a picture as one image that Claude Code passes to its model
untouched: at most 2,000 pixels on the longest edge, and at most 4,784 squares
of 28 pixels, so that a square picture goes at 1,932 by 1,932. Smaller pictures
are left unscaled. Claude Code shrinks anything larger without saying so, and
the dimensions given here would then be wrong.
[`WALDO_MODEL_IMAGE_MAX_EDGE`](configuration.md#runtime-settings) sets another
limit. The CLI returns the controller's own PNG at its captured size. An image
point maps into `logical_bounds` as follows:

```text
logical_x = origin.x + image_x * width / model_image_pixels.width
logical_y = origin.y + image_y * height / model_image_pixels.height
```

Positions in actions are desktop-logical coordinates; output and window
identifiers come from Query. MCP returns the image as an image content block
and marks it `delivered_as_content` in the structured observation.

MCP images are WebP. Windows and text usually arrive lossless; a picture
that is smaller at quality 60, as one with a photograph in it is, arrives at
that quality. The format never changes a picture's size in pixels. For a client or
model that cannot read WebP, set `WALDO_MODEL_IMAGE_FORMAT=png` (see
[Configuration](configuration.md#runtime-settings)). An image with an edge
over 16,383 pixels, which WebP cannot hold, is sent as a PNG.

Small text is lost first when a picture is scaled down. An Observe of a
region returns that part of the screen as a picture of its own, unscaled where
it fits the limit.

Some clients show their model only a small picture. The Antigravity CLI shows
an image in the call that took it only if it has 10,240 bytes or fewer and
about 4.19 million pixels or fewer, and saves any other to a file the model has
to open. One that it shows it first shrinks to 2,000 pixels on the longest edge.
Its plugin therefore sets `WALDO_MODEL_IMAGE_MAX_BYTES`, and MCP sends a picture
in up to nine parts, each within that many bytes and within the size Claude Code
leaves untouched. The picture goes at full size where the parts can hold that,
and otherwise at the largest size Waldo finds that they can, after a few tries
so that an Observe stays quick. The result then carries
one image content block for each part, each after a line of text such as
`Part 2 of 4: {"image_pixels":{…},"logical_bounds":{…}}`, and the observation's
`image.parts` lists the same in order. An image point in a part maps into that
part's `logical_bounds` by the formula above, with the part's `image_pixels`
in place of `model_image_pixels`, which still describes the whole picture. A
very full screen, which nine parts can't hold even at half its size, is sent
whole, within the size Claude Code leaves untouched. An Observe of a region
makes a picture with fewer bytes.

Geometry-dependent actions cite the observation used for their coordinates,
and `continue_from` must name an observation of exactly the same source.
Changed output layout, geometry or relevant focus can make that grounding
stale.

When an action may change the screen, Act samples the returned source for
changes. It uses the grounding frame as its baseline when it shows that
source, and the first sample otherwise.
`completion_evidence.frames_compared` counts the frames it compared with
one before, and `frame_state` describes those comparisons: `unchanged`
means none of them found a change, and beside a count of 0, as after a
batch that needed only one capture, it means nothing was compared.
[Verification](#verification) gives the one case in which it says `changing` for
another reason. A `frame_changed` predicate in `verification` compares the
returned frame with the earlier observation it cites of the same source.

An `executed` receipt confirms dispatch, not application completion.
`application_outcome` and `completion_evidence` report what post-action evidence
supports. The outcome is `inconclusive` for a batch that did not run to
its end, whether stopped or failed; for one whose every action ran but
whose result observation could not be captured or whose verification could
not be evaluated; for one whose application frame was still changing when
sampling ended, however it ended; for one where a terminal's cursor blinks in
a cell that an earlier frame shows empty, so that it may have come there; and
for one with an action that changes the
screen (a pointer, key, text, accessibility, window or workspace action) where
no two frames were compared. Otherwise the batch's condition decides: its
`verification` predicates, or, where it declares none, a final wait. The
outcome is `completed` when every verification predicate held, or, with
none declared, when the last action is a wait whose predicate held;
`failed` when every verification predicate was false; and `inconclusive`
when they disagreed, or when the batch has neither verification nor a
final wait that held.

Batches stop at a failed or unverifiable execution boundary. Earlier actions
keep their effects. After a dispatch refusal, Act attempts one fresh observation
and returns its receipts. An indeterminate receipt means an action may have
executed.

### Errors

An error has a `code`, a `message` that gives the cause, and `retryable`, which
says that another try may succeed. Go by the message as well. Some errors marked
retryable need the request changed first, such as a click outside the cited
picture. And `lease_held` is marked not retryable while a batch of the caller's
own is running: send the new `act` once that batch has ended.

Where an error stands says what ran:

- An error with no receipts means the whole request was refused and nothing
  ran, with two exceptions after an `act`: a `backend_failure` whose message
  says the action may have executed, and `internal`. After either, observe
  first.
- An error in a receipt belongs to the action that stopped the batch. The
  actions before it ran, and those after it did not.
- `completion_error` reports a problem once the actions had finished or
  stopped: the closing observation could not be taken, `verification` could not
  be measured, or none of its predicates held. Where some held and others did
  not, or the application's frame was still changing, there is no error, and the
  `verification` list shows which were false.

`retryable` does not mean that a whole `act` can be sent again. Each `act` runs
from its first action, so where any action ran, or may have run, sending the
same one again can repeat it. Observe, and send only what is still to do.

| Code | Means |
| --- | --- |
| `invalid_request` | The request is malformed or asks for something Waldo does not do, as the message says. Change it before sending it again |
| `unsupported_capability` | The desktop, the source or the route cannot do this. Query's `limitation` gives the reason where a backend is the cause |
| `permission_needed` | The request is about the live desktop and the person has not said yes ([Permission](#permission)) |
| `unknown_desktop` | The controller serves no desktop by that identifier, or served one that has ended, and then the message says how: closed with `waldo end-desktop`, closed by Waldo after a long time unused or as it shuts down, or stopped with its compositor or session bus |
| `stale_observation` | Waldo does not hold an observation the request names, for this connection on that desktop, or no longer keeps the pixels a comparison needs |
| `focus_changed` | The focused window is not the one the cited observation recorded, input or a `window` or `workspace` action earlier in the batch may have given another window the focus, or focus left the field or the window text was going to. From an `observe`, the window named as its source is shown and does not have focus |
| `geometry_changed` | The observed window or its output has moved, changed size or been transformed since, or an earlier action of the batch moved or resized a window |
| `target_lost` | A window, workspace or output the request needs has gone, a window to be observed is on a workspace its output does not show, or, for an action on an element, the window the observation named in `accessibility_window` is no longer on the workspace the output shows |
| `stale_accessibility_target` | The element is no longer as the observation had it, or is in a window the batch may not act on ([Reading a window beside the focused one](#reading-a-window-beside-the-focused-one)) |
| `lease_held` | Another connection drives the desktop, a lease on it is still being released, or a batch of the caller's own is still running |
| `not_lease_owner` | A handover came from a connection that does not hold the lease, or a clipboard guard belongs to another driving session |
| `wait_failed` | A `wait` reached its timeout before its predicate held, or the window did not show that it had handled the input before a `text` action ([Text after other input](#text-after-other-input)) |
| `verification_failed` | In a receipt, Waldo asked the application for something and did not then see it done. In `completion_error`, no `verification` predicate held |
| `cancelled` | A Stop, a cancellation or the controller's shutdown ended it or withdrew it, or an `act` brings back a permission question that is no longer waiting for its answer ([Permission](#permission)) |
| `backend_failure` | Something Waldo drives the desktop through failed |
| `incompatible_schema` | The client and the controller come from different builds ([Schema majors](#schema-majors)) |
| `unknown_connection` | The request names a connection the controller does not have, as in a handover |
| `internal` | Waldo itself failed |

After an `act` refused with `focus_changed`, `geometry_changed`, `target_lost`
or `stale_observation`, observe again and plan the batch from the new
observation.

An `observe` refused with `focus_changed`, `target_lost` or
`stale_observation` is refused again until its cause changes. Focus the window
or observe its output after `focus_changed`. After `target_lost`, use `query`
to see which windows and outputs there are, and focus the window if it is still
open. Leave out `continue_from` after `stale_observation`.

[When text entry refuses](#when-text-entry-refuses) says what the codes mean
for text.

### A batch a Stop interrupts

A Stop ends a running batch once the action under way returns, and the
result's `stop_reason` is `cancelled`. The interrupted action is `failed`
with the code `cancelled` where it had sent nothing, as for a wait, a
capture whose last frame the Stop overtook, or keys not yet queued. It is
`indeterminate` with `cancelled` where something may have reached the
application, such as keyboard events already queued or a pointer path under
way. The actions after it are `not_executed`. A Stop that arrives between two
actions interrupts neither: the rest are `not_executed`, and no receipt is
`failed` or `indeterminate` on its account. One that arrives while Act takes its
closing observation leaves every receipt as it was.

Waldo gives up an accessibility request that the application has not answered
when a Stop comes. What the receipt of an accessibility action, or of text by
the `accessibility` route, then says depends on how far the action had got:

- Where the request to act had not been sent, it is `failed` with `cancelled`,
  and the application was asked to do nothing.
- Where the request had been sent, or Waldo was reading its effect, it is
  `indeterminate` with `cancelled`. The application may still carry it out.
- `set_text` looks at the element until it shows the result. Where Waldo first
  sees the Stop just after a look that did not show it, the receipt is
  `indeterminate` with `verification_failed`.
- An `invoke` of the element invoked just before waits up to 0.3 seconds for the
  button to let go of that press. A Stop meanwhile leaves it `failed` with
  `cancelled`, not sent. Where another element has taken its place by then, it is
  `failed` with `stale_accessibility_target`, and nothing is pressed.
- `invoke` and `set_value` read nothing back, so a Stop that comes after the
  application's answer leaves them `executed`.
- Text that replaces a selection is two requests, one to remove the selection and
  one to put the text in. A Stop between them leaves the selection gone and
  nothing in its place, and the receipt's message says that the selection was
  deleted. After both, a Stop that comes before the field shows the text can
  leave the caret somewhere other than after it.

A paste whose text is already on offer is `indeterminate` whether or not its
chord was sent, as [When text entry refuses](#when-text-entry-refuses)
describes.

The result of a batch the Stop interrupted carries no observation. One
whose closing observation the Stop interrupted carries the last frame Waldo had
finished with before it, or none where there was none yet. A frame that Waldo
was still reading, or comparing with an earlier one, is dropped. Where
the cited observation asked for accessibility state and Waldo was to read
it from a window's application, that state is read once sampling ends, and a
Stop then or earlier in the closing observation leaves the result with no
observation. Verification is skipped unless it had already begun; a Stop that comes
during verification leaves the closing observation in the result.

A batch cut short because its private desktop ended has a `completion_error`
with the code `unknown_desktop`, which says how the desktop ended. Keyboard and
pointer input it had sent is `indeterminate` and never `executed`, since the
window it went to may have closed before taking it in. Where Waldo ended the
desktop, the action under way and the `stop_reason` read as after a Stop. Where
the desktop's compositor or session bus stopped by itself, they can instead give
the failure the action met, such as `backend_failure`.

## Reading a window beside the focused one

An observation that asks for accessibility state reads the elements of the
window that has focus. Name another window's ID in `accessibility_window`
to read that window's elements in place of them:

```json
{"source":{"type":"output","output_id":"OUTPUT_NAME"},"include_accessibility":true,"accessibility_window":"WINDOW_ID"}
```

The window keeps its place and the focus stays where it is. An `invoke`,
`set_text`, `set_value` or `select` on one of the elements, in a batch
citing that observation, reaches the window without focus too, and the
batch's closing observation reads the same window again, unless a `capture` in
the batch has it show another output. The application may still move focus
itself, as by opening a window in answer. An earlier `window` or `workspace`
action in the batch [has these refused](#actions), as it does any input.

- The window has to be on the workspace the observed output shows, when it is
  observed and again when each action is sent. Once it has moved off that
  workspace an action is refused with `target_lost`, and once it has closed,
  with that or `stale_accessibility_target`. Niri does not report where a
  tiled window is within a workspace's view, so Waldo cannot tell one that is
  scrolled out of that view, or covered by another window, from one in plain
  sight: the image shows which it is.
- The accessibility action `focus`, like pointer and keyboard input, needs
  the window to have focus.
- `focus` in the observation still gives the window that has focus, and
  gives a focused element only where that is the window read.
- `accessibility_window` without `include_accessibility` is refused with
  `invalid_request`.

## Accessibility limitations

Waldo reads the elements an application publishes on its accessibility bus
and lists up to 256 of them, with up to 512 characters of a text. Those the
application marks as showing are read before hidden ones, such as background
tabs and closed menus, up to 1,024 of them, from the window inwards. Where more
than 256 were read, Waldo fills the list in this order, where a usable element
is one marked as taking the focus, a selection, a tick, text or unfolding, or one
that lists an action that does what a click on it does:

1. the window itself and the element that has the focus;
2. the usable choices of a drop-down list that has the focus, shown or not;
3. other usable elements that are showing;
4. other elements that are showing and have a name or text; and
5. the rest.

In a list filled this way a usable element that has no words of its own, as a
card in a shop or a feed has none, gives the words within it as its `text`, up to
512 characters. Its `children` are the listed elements that lie nearest within
it, whether or not others lie between.

In a window with more than 1,024 elements showing, a button deep inside it can
be missing. For the words within its usable elements, Waldo reads up to 1,024
more, the first words of each before any others. On a page so large that these
run out, the elements read last can be listed without words. Where an application publishes nothing, no elements are listed, and
an agent works in its window from the picture, with pointer and keyboard.

Many applications publish their elements only while accessibility is turned on
for the desktop they run on:
[Browsers and other applications that wait to be asked](#browsers-and-other-applications-that-wait-to-be-asked)
says which.

Where an observation asked for accessibility state and it is missing or
partial, `accessibility_limitation` says why.

No accessibility state was read, and `accessibility_available` is false,
where:

- the desktop has no accessibility backend, for the reason Query's
  `capabilities.accessibility` gives;
- no window has focus and the observation named none in
  `accessibility_window`;
- the window it named there is not open, or is not on the workspace the
  observed output shows;
- Niri does not report the window's process, so its accessible
  application could not be identified;
- the window's tree was not found, because no accessible application was
  shown to be the window's own, because its application was found but none
  of its windows could be told to be the observed one, or because the
  search was left incomplete: an application or window of the owner could
  not be read or went away during the search, an application's process
  could not be learnt, or the search stopped at its bound. Another
  observation may get past an incomplete search, but not one that stopped
  at its bound;
- the accessibility snapshot failed, with the reason it gave.

The elements were read but are partial where:

- the window has more elements than are listed, so an element missing from
  the list is not thereby absent; the limitation says whether any that are
  showing may have been left out;
- a Chromium window's page listed no elements within a second, because it is
  empty or because the browser had not finished listing it;
- the application's coordinates could not be anchored to the window's
  place on the screen, so the elements below the window carry no `bounds`
  while their other fields still hold. This is usual for a tiled window, whose
  place Niri does not report. The window's own element still carries the
  window's bounds where Niri reports them within the observed area.

Where several apply, the limitation gives each, separated by a semicolon.

Waldo connects to your own desktop's accessibility bus once, as `waldod` starts.
If that failed, accessibility stays unavailable there until you restart the
service with `systemctl --user restart waldod`, which also ends every private
desktop.

## Browsers and other applications that wait to be asked

Firefox, Chromium browsers such as Chrome and Brave, Electron applications and
Qt applications publish their elements only while the desktop's accessibility
switch is on. Applications built on GTK 4 publish theirs either way.

A private desktop has a switch of its own, which Waldo turns on before
anything is launched there. On your own desktop Waldo leaves the switch as it
finds it, and reads whatever is published.

In a browser's page an agent can press buttons and links, tick boxes and
choose options, tabs, tree items and rows while another window has focus. Text
and closed drop-down lists differ between browsers:

- **Text.** `set_text` fills a field in a Firefox page. Chromium browsers and
  Electron take no text for a page's fields that way, so it is refused with
  `unsupported_capability`, and typing there needs the window in front.
- **Drop-down lists.** Chromium lists the options of a closed one. Firefox
  lists them once it is open, and then those in view.

### Choosing an option

`select` chooses an option, tab, tree item or row. It is `executed` once the
option shows as chosen, or has left the screen with the menu it was in. It leaves
an option that is already chosen as it is, and refuses a disabled one with
`unsupported_capability`, sending nothing. Where neither is seen within a
second it is `indeterminate`, as with a list a page draws itself without marking
what is chosen.

In a browser or an Electron application, `select` does what a click on the
element would, so a page that opens a row when it is clicked opens it. A row
that is already selected is sent nothing, so it does not open. In a list that
takes several choices, it adds to the choice in Chromium and replaces it in
Firefox. An element the browser does not list as one that can be selected, such
as a button, is refused with `unsupported_capability` and nothing is sent.

Outside a browser, `select` works in lists, trees and tabs. In a drop-down or a
menu, Qt and GTK applications only highlight what is selected that way and keep
the value they had, so Waldo refuses it with `unsupported_capability` and sends
nothing. What chooses the option there depends on the application:

- **GTK 3.** Invoking the option's own `Click` action chooses it, with the
  drop-down open or closed. An option listed as a table cell has none, and takes
  the keyboard or the pointer.
- **GTK 4 and Qt.** The option takes the keyboard or the pointer, in the window
  that has focus: open the drop-down, move to the option with the arrow keys and
  press Enter, or click it. The `Toggle` action Qt lists on an option does not
  choose it.
- **A drop-down that can be typed in.** `set_text` on its text field sets the
  value in Qt.

### Turning accessibility on for your own desktop

With the switch on, an agent you have allowed onto your desktop can work in
your browser without taking your pointer or keyboard, save where it has to
type into a Chromium page.

```sh
busctl --user set-property org.a11y.Bus /org/a11y/bus org.a11y.Status IsEnabled b true
```

- **What notices.** Firefox and Qt applications that are already open publish
  their elements at once. Chrome, Brave, other Chromium browsers and Electron
  applications look at the switch only as they start, so quit and reopen them.
- **What it costs.** Browsers do more work on every page, which shows on very
  large ones: in one rough test, a page of 6,000 rows took Firefox about twice
  as long to rebuild, and Chrome several times as long to update.
- **How long it lasts.** It is saved with your desktop's settings, as
  `toolkit-accessibility`, so it can stay on after you log out.

To turn it off, run the same command with `false` in place of `true`, then
restart the applications that were publishing. Changing the saved setting with
`gsettings` instead leaves the switch on until your session ends.

## An application that has stopped answering

Every call Waldo makes on the accessibility bus ends within 2000 ms, so
an application that has hung holds no request longer than that for each
call it leaves unanswered. An observation's limitation, and the `backend_failure`
of an accessibility action, a wait on an element or a text held back behind other
input, then say "the application did not answer its accessibility bus within
2000 ms":

- An observation that asked for accessibility state still returns its
  image and geometry. Its `accessibility_limitation` says the snapshot
  failed for that reason, and no elements are listed.
- An accessibility action whose reads ahead of the request went unanswered
  is `failed`: the application was asked to do nothing. One whose request
  to act was sent and not answered, or whose read after the request went
  unanswered, is `indeterminate`. A wait on an element predicate fails at
  the first read that goes unanswered, without waiting out its timeout.
- Text entry ends its search for the focused field at the first unanswered
  call. The automatic route then types with the virtual keyboard, and
  pastes with nothing to read back where the text holds a line break or a tab,
  or where the keyboard refuses before
  sending anything, as for a character the layout cannot type. Typed text is
  then `executed`, and nothing says that the application did not answer. The
  clipboard-paste route pastes with nothing to read back, and the
  accessibility route refuses with `unsupported_capability`. Text that
  follows other input in its batch is refused by every route instead, since
  nothing shows where that input led.

Pointer, keyboard and window actions do not depend on the accessibility bus and
are still sent; their receipts confirm dispatch only, and an application
that is not answering may handle what it was sent once it answers again.

A Stop does not wait for the application, except for one that may yet ask for
[the text of a paste](#clipboard-paste). It gives up a call that is still
unanswered and releases the lease; [A batch a Stop
interrupts](#a-batch-a-stop-interrupts) says what the receipts then hold.
Waldo does not end the application.

## Clipboard reads

A `clipboard_read` takes the MIME type it names as the clipboard offers
it. A `text/*` type named without a parameter, such as `text/plain`, is
also answered from the same type offered as `charset=utf-8` (or `utf8`,
in any letter case) and nothing else, which is how GTK applications offer
text; no other charset stands in. A read of a type the clipboard does not
offer fails with a retryable `backend_failure` whose message names the
first sixteen types on offer and counts the rest as `and N more`. A name
longer than 96 bytes is cut there and marked `…`, so it cannot be asked
for as printed. A read of an empty clipboard fails with a retryable
`backend_failure` saying the clipboard is empty, and names no types. A program that does not
deliver what it offers within five seconds fails the read in the same way. A
representation larger than 16 MiB fails the read with
`unsupported_capability`, and no bytes are returned. The receipt returns the
MIME type the bytes were offered under and the original bytes in
`data_base64`. Supported text representations also provide a decoded `text`
string. Waldo supports UTF-8, US-ASCII and ISO-8859-1 for
`text/*`, assumes UTF-8 if no charset is given, and decodes the Wayland and
X11 text aliases `UTF8_STRING`, `TEXT` and `STRING`. The string is omitted
when the encoding is unsupported, the bytes do not decode, or the JSON
string's contents would exceed 16 MiB after escaping.

## Text entry

Text entry finds the element that has focus when the action runs, in the
window Niri has focused, so it needs no earlier accessibility observation.
Text that follows a click or a key in the same batch is held back until the
window shows where that input put the focus, and is refused where it does not
show it in time ([Text after other input](#text-after-other-input)).

A text action names its route in `route`:
`automatic`, `accessibility`, `clipboard_paste` or `virtual_keyboard`. The
protocol refuses a text action without it as an invalid request, and the MCP
tool takes one as `automatic`. Except after other
input, the automatic route tries the accessibility route first. Where that is unavailable, it pastes
where it could read the focused field, and so can check the paste
afterwards, and otherwise types with the virtual keyboard, trying the
other of the two only where the first refused before sending anything. Text
that holds a line break or a tab it never types: it pastes that, whether or not
it can check the paste, and gives the paste's refusal where there is one. It
tries no other route after a `focus_changed`, `stale_accessibility_target`
or `cancelled` refusal, nor once a route is `indeterminate`.

Every text route places its text the same way: at the caret, or in place of
the selection, with the rest of the field as it was. Line breaks and tabs
differ by route. The `virtual_keyboard` route types a line break (`\n`, `\r` or
`\r\n`) as one Return key press and a tab as a Tab key press, which the
application handles as keys: a chat box may send the message, a single-line
field may submit, and Tab may move
focus. The other routes put the characters in, `automatic` among them.
The accessibility route sets that edit through the field's editable-text
interface and leaves the caret after the text, as a paste or typing would; it
enters ASCII text only, since toolkits count the length of other text
differently, and is unavailable for text holding any other character. In rich
text it is unavailable where the caret or the selection may be inside a
paragraph, a list or a link, since the field's interface would replace the
whole of it. A selection is removed first and the text put in its place by a
second request. The route reads
the field back and receipts the entry `indeterminate` when it cannot: in a
password field, when the field does not show the text before the deadline, or
when it does not answer the edit within two seconds and so may not have taken
it. It is given two seconds to show the text, too, and longer where the
application is slow to answer ([Slow applications](#slow-applications)).
Setting a whole field is the accessibility action's `set_text` operation
instead. It too reads the field back, and receipts the operation
`indeterminate` where the field gives no text to read, or does not hold the
text and nothing else before the deadline.

### Text after other input

An application handles a click or a key when it comes to it, and until then
shows the focus where it was. So text that follows such input in one batch is
held back until the window shows that it has handled the input. It is then sent
as keyboard input itself, typed or pasted, which the application comes to after
what was sent before it. One batch can fill in a form this way: click the first
field, enter text, press Tab, enter text, press Return.

The window shows that it handled an input when the focus moves to another
element, or the focused element's length, caret or selection changes. Waldo
cannot tell what caused a change, so one that something else made, such as a
page that rewrites its own field, counts as well, and the text can then go in
before the input has moved the focus. Pointer movement, scrolling, releases and
modifier keys on their own are not waited for. An accessibility action that sets
the focus or a field's text is confirmed by its own receipt, and so is text that
was pasted or entered through accessibility.

Some input can leave everything as it was. Text may follow three kinds of it
with nothing shown: at once where the field is empty, and after half a second
where it holds text or gives Waldo none to read.

The first is a click in the field that already has the focus, where all of this
holds:

- It is a click of the primary button, with no key held in the same batch.
- It is a single click, or the field is empty.
- The application gives the field's text to read.
- Waldo can tell that the field is under the click, for which it has to know where
  the window is.

Waldo knows where a floating window is, and a tiled window as large as its
output. Any other tiled window it looks for in a picture of the output, by the
focus ring, border or gap round it, which has to be of one plain colour. It does
not find a window that:

- has a wallpaper or most gradients straight round it;
- touches another of the same colour;
- lies partly outside the output; or
- reaches the edge of the output and shows only one of its sides, as a window of
  full height does in a layout without gaps.

Any other click with nothing to show has the text after it refused, as it may
open a menu or another window. Where you can't count on all of this, send the
click in one batch, look at the picture it returns, and send the text as the
first action of the next.

A click in the field that has the focus also lets text follow where the input
before the click showed nothing, as a drag across an empty part of a window
does. The application comes to that input first and to the click after it, so
the click puts the focus back in the field whatever the earlier input did. Where
the window no longer shows its focus after the click, the text is refused. The
text, or `ctrl+a` and the text, must come straight after the click.

The second is `ctrl+a` in a text field, which in most applications selects what
the field holds and leaves the focus where it is. Text follows it at once in a
field that Tab has just selected whole, too, and as soon as the selection
appears in any other. Waldo does not know what `ctrl+a` does in an application:
where it does something else, the text goes in and replaces nothing.

After a click, Waldo looks for the click and `ctrl+a` together. A selection that
appears in the element that had the focus shows that the click left it there. So
a click in a field that holds text, `ctrl+a` and new text replace what the field
holds, even where Waldo cannot tell where the window is, provided that the
application shows the focus move to the field or, where the field had it
already, the selection being made. Where neither appears, because the field is empty, was selected whole
already or belongs to an application that is slow to show it, the click has to
be one that text may follow by itself.

The third is `ctrl+l` or `alt+d` in Chromium or Firefox while the address bar,
or another text field of the browser's own, already has the focus, as the
address bar has in a new window. `ctrl+t` counts too where that field is empty.
From anywhere else these keys move the focus, which shows. So `ctrl+l`, an
address and Return in one batch can open a page whether the focus was in the
page or in the address bar.

The text is refused, and nothing of it entered, where:

- **the window shows nothing in time**, or the focus ends on something that
  takes no text, or on nothing: `wait_failed`. The input may still be about to
  move the focus. It may also have had nothing to change, as a click has in
  an empty field that already had the focus, where Waldo cannot tell that the
  field is under it. The time is two seconds in which nothing new shows, and
  after typed text half a second more for each character, for up to 60 of them. A window that keeps changing, or whose
  application is [slow to answer](#slow-applications), is watched for up to ten
  seconds longer. A field that gives no text to read never shows what was typed
  into it, so a later text in the batch is refused;
- **a browser does not show where its focus was** before the input: also
  `wait_failed`. Its page may still be loading, or two of its windows may have
  the same title and size, which leaves Waldo unable to tell them apart. An
  empty page, such as `about:blank`, looks the same as one still loading. While a
  page has yet to show its focus, text can still follow input that moves the
  focus to the address bar;
- **another window has the focus**, as where the input opened a dialog:
  `focus_changed`;
- **the application does not answer** its accessibility bus:
  `backend_failure`;
- **the action names the `accessibility` route**, which does not go through
  the keyboard and could overtake the input: `unsupported_capability`.

After a refusal, look at the returned picture and send the text as the first
action of the next batch. Where an input is known to change nothing, or the
text goes to something that is not a text field, such as a canvas, put a
`wait` for that element's `focused` state between the input and the text.

By `automatic`, text after other input is typed where it is all ASCII, and
pasted where the keyboard refuses before sending anything. Other text is
pasted where the field can be read, and otherwise typed. Text that holds a line
break or a tab is pasted, never typed.

Some windows do not show their focus at all: the desktop has no accessibility
backend, the window has no accessibility tree, or it lists too many elements to
reach the focused one. Waldo then has nothing to wait for and sends the text
straight after the input. The application handles the two in order, so the text
goes wherever the focus is once it has handled the input, and nothing in the
result says where that was.

An input that opens a window can give it the focus only after the text was sent,
and the text then goes to the first window. This can happen in a window that
does not show its focus, and also after an input that changes the focused field
before the window opens, as Return can, or a click followed by `ctrl+a`: it
counts as handled at the first change. Send such input in a batch of its own.

### Slow applications

On a computer short of memory or of processor time, an application can take a
good part of a second to answer each question Waldo asks it. Text entry waits
for such an application:

- Before text goes into a field, Waldo asks whether the field still has the
  focus. It waits up to ten seconds for all of the answer, and up to two for
  each question. Where one goes unanswered, no text is entered.
- The search for the field that has the focus comes before that, and ends after
  about a second. Where it has not found the field by then, `automatic` types the
  text, or pastes it where it holds a line break or a tab, and checks only that
  the window still has the focus.
- Where Waldo waits for a window to show something, as the focus moving or the
  text arriving, an application that is slow to answer has up to ten seconds
  more than one that answers promptly.

A Stop ends each of these waits. Where it interrupts a paste, the application
may still be given time to ask for the text ([Clipboard paste](#clipboard-paste)).

### Clipboard paste

The clipboard-paste route first saves what the clipboard holds, in every type
offered. It is refused, with nothing pasted, where that comes to more than
16 MiB or its owner does not deliver it within five seconds. `clipboard_preserve`
has the same limits. The text itself is offered as up to five types, which
together may not pass 16 MiB, so the longest paste is between 3 and 4 MiB of
text.

The route offers the text until the paste is seen in the field, and otherwise
for at least five seconds from the paste chord. An application that asks for the
text after the earlier clipboard is back is given that instead, so it has those
five seconds to ask. That some program has read the text does not end the offer:
a clipboard history reads each new clipboard at once, and an application can keep
one of its own.

When the action ends, and how long the text stays on the clipboard, depend on the
field:

- Where the field can be read, the action ends as soon as the text shows, and the
  offer with it. Where the text does not show by the time the five seconds are up,
  and no program has read it, both end then. If one has, Waldo goes on looking,
  and the text stays on the clipboard until it gives up. That is about a second
  more for a short field, and longer for a long one or where the application is
  [slow to answer](#slow-applications).
- Where the field can't be read, as in a terminal or a password field, the action
  ends about a second after the first program has read the text, or once the five
  seconds are up where none has. After an earlier end the text stays on the
  clipboard for the rest of the five seconds, while the agent goes on.

`Ctrl+V` pressed while the text is on the clipboard, by the agent or by you,
pastes it again.

Whatever uses the clipboard next waits until the earlier contents are back:
another paste, and each `clipboard_read`, `clipboard_write`,
`clipboard_write_offer`, `clipboard_preserve`, `clipboard_restore` and
`clipboard_keep`. So does the end of the driving lease, and a Stop is answered
after that. Keys and buttons held on the paste's desktop are released first. A Stop
that ends leases on several desktops ends them one after another, so what is held
on a later one is released only once an earlier one has finished.

Waldo stops writing to a reader that has taken nothing for a second, as it does
for every clipboard offer it serves, so a reader that stalls can end up with
only part of the text. As the lease ends, once the five seconds are up, Waldo
waits for no reader at all: one still reading keeps what it has so far.

Once the offer is over, whether or not the paste failed, Waldo puts back what the clipboard held
before, while the clipboard still holds the paste's own offer; a program that
took the clipboard in the meantime keeps it, and the receipt does not change
for that. That holds for the paste's own restoration. Where the lease also
holds a `clipboard_preserve` guard when it ends, Waldo then puts the guard's
snapshot back with no such check, over whatever a program has offered since,
unless the paste's own restoration has failed for good, as below. Where Waldo
has seen a program take the clipboard before the paste chord, no chord is sent
and the paste fails with a retryable `backend_failure`; the last check before
the chord asks the compositor nothing, so a takeover Waldo has not yet been
told of is followed by the chord. The automatic route goes on to type the text
with the virtual keyboard only where it pasted first and the text holds no line
break or tab; otherwise the refusal of the paste is its answer. Waldo serves the contents it put back from `waldod`
itself, and so it does what `clipboard_write` and `clipboard_write_offer` put on
the clipboard. They last only while `waldod` runs: stopping or restarting the
service, as an upgrade does, leaves the clipboard empty unless a clipboard
manager kept a copy.

Waldo reports the paste indeterminate when it cannot read the expected value
back from the focused field, or when restoring the clipboard fails before the
action ends. A later failure is reported as the lease ends. While a failed
restoration stands, clipboard writes, `clipboard_preserve`, `clipboard_keep` and
pastes are refused, and what follows depends on how it failed:

- If restoration fails before writing, Waldo retries at the next paste or
  clipboard action, which goes ahead where that succeeds, and again at lease end,
  when it can still check ownership. Stop also defers restoration to lease end.
  The clipboard's `limitation` in Query explains why writes are blocked.
- If restoration begins writing and fails, Waldo does not try it again. It tries to
  withdraw only its own offer by disconnecting the source. A `clipboard_preserve`
  guard is kept until the lease ends, and can still be restored until then.
  Where none has been by the end of the lease, Waldo discards the saved contents
  and the guard, whose snapshot is then not put back.
- If the attempt at lease end fails, Waldo withdraws and discards in the same way.

After either failure Waldo gives no confirmation of what the clipboard now holds,
and a failed withdrawal can leave the pasted text on offer. The next lease can
write again.

A `clipboard_restore` of a preservation the lease holds still runs while the
refusals last, and lifts them where it succeeds.

Where putting a guard's snapshot back fails at the end of a lease, Waldo
discards the snapshot with the guard and does not try again, since a later try
could replace something you have copied since. The attempt may already have
changed the clipboard, so its contents are then not confirmed. The next lease
can write and preserve again. A handover that is refused after the clean-up
leaves the lease in place: the guard is then kept, clipboard writes stay
refused, and Waldo tries again when the lease does end.

A clean-up that fails at the end of a lease is reported in the
`cleanup_limitation` of the Stop or `waldo end-desktop` that ended it, or
of a handover that succeeded; a handover that fails after the clean-up
adds it to its error's message. A lease that lapses, whose connection
closes, whose private desktop ends without `waldo end-desktop`, or that
the controller's shutdown ends has no reply to carry the report, and the
controller writes it to its log instead
(`journalctl --user -u waldod`). So it does where the client of a Stop, a
handover or `waldo end-desktop`, or of an `act` whose result carries such a
report, has gone before the reply could be written.
Where the desktop is still served, the next `act` on that desktop to
return a result carries the report too, once, as
`previous_lease_limitation`, whoever sends it. That batch did not fail for
it: the field sets neither `isError` nor a failing exit status.

Readback needs an editable field that is not a password
field, with a readable selection or caret; the receipt says why readback was
unavailable. Waldo compares the text around the place, up to 512 characters on
either side of it, and the length of what lies beyond that. It waits longer for
a long field, by a tenth of a second for each thousand characters.

In rich text, as a mail or chat box in a browser holds, Waldo reads the
paragraph, list or link the caret is in, and any paragraphs the paste makes. How
many breaks part two paragraphs, and which kind of space stands between two
words, are left out of the comparison. The paste is `indeterminate` where the
editor arranges the text otherwise, as Chrome does with several lines pasted into
a list, and where too much is embedded around the place to be read in time.

### When text entry refuses

A text action that is `failed` entered nothing. One that is `indeterminate`
may have, and is never `retryable`: read the field before sending the text
again. Send the text by itself: the actions before it in the batch have run.

| Code | Comes from | Means | Next |
| --- | --- | --- | --- |
| `focus_changed` | Every route | The focused window is not the one the cited observation recorded, input earlier in the batch gave another window the focus or, by a route that checks the field, focus left the field after the action found it | Observe, put focus where the text belongs and send it again |
| `focus_changed`, `indeterminate` | `virtual_keyboard`, `automatic` | The window lost the focus while the text was being typed: a person turned to another, or one closed or opened. The typing stopped. The message says how many characters were sent, and how many of the last of those may have gone to another window | Observe, and read what the field holds before typing the rest |
| `stale_accessibility_target` | `accessibility`, `clipboard_paste`, `automatic` | Waldo could no longer read whether the field had focus | The same |
| `wait_failed` | Every route, after other input in the batch | The window did not show that it had handled that input, or the focus is on something that takes no text ([Text after other input](#text-after-other-input)) | Look at the returned picture, then send the text as the first action of the next batch |
| `unsupported_capability` | Every route | The route cannot enter this text here: no editable field for `accessibility`, text beyond ASCII or after other input by that route, or a [keyboard refusal](#keyboard-refusals). With `retryable` true, the `accessibility` route could not find the focused field | Use another route, or release the held key or lock. Where `retryable` is true, the same route can work later |
| `backend_failure`, `failed` | Every route | Something Waldo works through failed, or another program took the clipboard before the paste chord. `retryable` says whether the same request can succeed | Send it again where `retryable` is true |
| `backend_failure`, `indeterminate` | `clipboard_paste`, `virtual_keyboard`, `automatic` | The paste could not be confirmed in the field, the clipboard could not be put back, or the connection to the compositor failed after the keys were queued | Read the field first |
| `verification_failed`, `indeterminate` | `accessibility`, `automatic` | The text was sent and not seen in the field, or the field did not take one of the requests. The selection it was to replace may be gone | Read the field first |
| `invalid_request` | `virtual_keyboard`, `automatic` | The text has more than 65,536 characters, or a control character other than a line break or a tab. Where the action names `virtual_keyboard`, the whole `act` is refused and nothing runs | Paste a long text. Send control keys as `key` actions |
| `cancelled` | Every route | A Stop ended the action. `failed` where nothing had been sent, `indeterminate` where something may have been | Observe before sending anything again |

The `accessibility` and `clipboard_paste` routes check the field they found as
well as its window, and so does `automatic`, whichever route it takes, except
where it types ASCII text after other input in the batch. That typing, and
`virtual_keyboard` named in the action, checks the window alone and goes into
whatever has focus there.

A paste can be refused after its text was on offer, and a clipboard watcher
may then have a copy. Waldo puts the earlier clipboard back where the
clipboard still holds the paste's offer, and leaves another program's offer
where one has taken it. A restoration that fails makes the receipt
indeterminate.

A Stop that comes once a paste's text is on offer also leaves the receipt
indeterminate, because the clipboard has not been put back yet: Waldo restores
it when the Stop ends the lease, as [Clipboard paste](#clipboard-paste)
describes. Its code is `cancelled` where the Stop itself ended the action.
Where a check had already refused the chord, the receipt keeps that refusal's
code, and its message says what the keys were refused for, which is then the
only sign that no chord was sent. The message says that the clipboard is put
back as the lease ends. The batch's `stop_reason` is `cancelled` either
way.

### Keyboard refusals

The keyboard refuses typed text, a paste's chord and key actions in three
ways of its own. A compositor keymap Waldo cannot use, because xkbcommon
cannot compile it or because it defines no layout or has no Shift key, is
refused with `unsupported_capability`, which no retry mends; Waldo does not
fall back to the `XKB_DEFAULT_*` settings, and keys return once the
compositor sends a keymap Waldo can use. A layout or keymap that changed
between Waldo planning the keys and sending them is refused with a
retryable `backend_failure`, unless the keymap that replaced it is one
Waldo cannot use, which is refused with `unsupported_capability` as any
such keymap is. Waldo withholds the action's planned keys,
so the action can be sent again. Adopting a replacement keymap releases
keys held by earlier actions. An active layout outside the keymap in
use is refused, before any keys are planned, with a retryable `backend_failure`
that lasts until the compositor's active layout and keymap agree, so
sending the action again can meet it again.

Typed text is refused with `unsupported_capability` while a modifier key
that a `key` action pressed is held, or while a lock that Waldo's own key
presses turned on, such as Caps Lock, is still on. The refusal lasts until
a `key` action releases the modifier, or turns the lock off: a lock key
still held is released first, and then pressed and released once more.
The `automatic` route pastes instead where it can.

A chord uses keys that earlier actions are holding. It presses and
releases each remaining key once, leaving the earlier keys held. Typed
text presses and releases every key it types with, so text that needs a
key an earlier action is holding is refused with `unsupported_capability`
before any key is sent, as text is while a modifier or lock is active;
release the key first.

### Typing long text

Paste long text into an application that may stand still for several seconds.
The compositor disconnects an application that leaves too many keys unread, and
the application ends with whatever was open in it.

Typed text goes out in short bursts, each once the compositor has read the one
before, so long text waits for a compositor that falls behind and goes on as it
catches up. No key is down between bursts, so nothing repeats during a wait. A
compositor that reads nothing for ten seconds fails the action.

The bursts are at least four milliseconds apart, and how many characters fit in
one depends on the keys they take. Eight do where each is a single key, such as
a small letter on most layouts, which makes at most some 2,000 characters a
second. The longest text the keyboard takes is 65,536 characters, and at that
rate it needs just over half a minute. A character that needs a press of Shift or
AltGr to itself takes four times as long, so the longest text can take over two
minutes, and over four where each character is a dead key and a letter that both
need one.

Before each burst, and once more after the last, Waldo looks whether the window
the text began in still has the focus, and types no more once it has lost it.
The compositor can move the focus in the moment between a look and the burst
that follows, so that one burst can reach the other window. The receipt is then
`indeterminate` with `focus_changed`, and says how much was sent. A line break
that ends the text goes out by itself after a look of its own. Waldo does not
look after it, since it may well close the window.

`executed` says the keys were sent, not that the application has handled them:
an application can take many seconds more over long text.

A Stop during keyboard preparation leaves the action's keys unsent. If Stop
interrupts dispatch after keyboard events have been queued, the receipt is
indeterminate with code `cancelled`: some events may already have reached the
application. Waldo goes on looking for a Stop after it queues the last key,
until it has seen that the window kept the focus, and one seen there gives the
same receipt. Only a Stop that arrives later leaves the action the receipt it
earned, `executed` or indeterminate with the keyboard's own error, and the
batch's `stop_reason` is `cancelled` all the same. Stop releases keys held by the batch or by earlier actions in
the lease, and reports any release failure in `cleanup_limitation`.

## Schema majors

A client names the protocol's schema major in the `hello` it opens its
connection with, and `waldo schema` prints the major as `schema_major`. The
controller serves only a client that names the controller's own major; any
other gets an `incompatible_schema` error that gives both numbers.
`./install-local` installs both ends together, so that error means one of them
is still running from an earlier build: quit the app the agent runs in and open
it again, so that it launches the installed MCP server, or restart the controller with
`systemctl --user restart waldod`.

A request document you kept under an earlier major may need changing before
the CLI replays it as it first ran. Each major says here what it changed and
what to do:

- **Major 5** makes a desktop identifier a code of two words, such as
  `rampant-badger`, where major 4 took a number. A kept document that names
  a desktop by number named one of a controller run that has since ended,
  so no number has a code to replace it with: Query again and use the
  `desktop_id` the result gives.
- **Major 4** limits pointer path durations and wait timeouts to 60,000
  milliseconds, matching the existing drag limit. For a longer path, divide
  it into successive actions of at most 60,000 milliseconds. For a longer
  wait, use successive batches grounded on fresh observations. Remove
  fields that the selected request variant does not take.
- **Major 3** names desktops on the wire. Observe and Query results say
  which desktop they describe, Query lists every desktop the controller
  serves, and Observe, Query and Handover requests can name one. EndDesktop
  and PrepareLaunch also name a desktop. Observe and Query that name no
  desktop select the caller's own private desktop, and the CLI refuses to
  send one without `--desktop`. Every request was about the live desktop
  under major 2: to replay a document major 2 accepted, add
  `"desktop":{"type":"live"}` to an Observe or Query document, or give
  `--desktop live`.
- **Major 2** names a window's workspace by identifier. The window
  operation `move_to_workspace` takes `workspace_id`, a workspace's
  identifier from Query, where major 1 took `workspace`, a workspace name.
  To replay a major-1 document, replace its `workspace` with the
  `workspace_id` Query gives for that workspace.

## Scope and limits

The live desktop is the Niri session named in `waldod`'s own environment:
the compositor reached through `NIRI_SOCKET` and `WAYLAND_DISPLAY`, and the
session bus `DBUS_SESSION_BUS_ADDRESS` names, or else the one in
`XDG_RUNTIME_DIR`, through which the accessibility bus is found. Query
reports which backends are available and, for each unavailable one, its
`limitation`.

- A private desktop runs Niri on an off-screen Xvfb display, with its own
  Wayland output of 1920 by 1080 pixels at scale 1, input seat, clipboard,
  D-Bus session bus and accessibility bus. It requires `niri`, `Xvfb`,
  `dbus-daemon`, `systemd-run`, `systemctl`, `busctl` and GNU `timeout` on
  `PATH`, a running systemd user manager to contain the desktop's processes,
  and an AT-SPI service that answers on a private session bus. Query's
  `private_desktop` capability reports what is missing. The controller
  checks the AT-SPI service when it starts and keeps the answer. A Query
  made once the kept answer is a minute old still reports it and starts a
  new check in the background, so installing or removing the service shows
  in a later Query; a private desktop that starts, or fails because its
  accessibility bus gives no answer, also updates the answer. A check that
  could not end the processes it started is not repeated: from then until
  the controller restarts, only a private desktop's start updates the
  answer.
- Query's `capabilities.x11` describes the desktop queried. Private
  desktops use Niri's XWayland integration, which needs Xwayland and
  xwayland-satellite with on-demand activation support. When X11 is
  available, `waldo launch` gives applications that desktop's X display.
  Otherwise Query explains the limitation and Wayland launches still work.
  On the live desktop, Query reports X11 available only where Niri itself
  opened the X11 display; an X server Niri did not open is not reported.
- A private desktop ends two hours after the last request that used it
  finished; the two hours are not a setting. A Query, Observe, Act, launch
  or Handover on the desktop uses it, and so does `waldo screenshot`; Stop
  and `waldo desktops` do not. A desktop is never ended for idleness while
  a request or batch on it is under way. Stop releases the driving lease and
  leaves the desktop open.
- The controller checks about every half minute for desktops whose compositor
  or session bus has stopped, and begins closing their desktops, cancelling any active batch. Until
  closing begins, the owner's requests for `private` can return retryable
  `unknown_desktop`. Once closing begins, the owner's next request for
  `private` starts a replacement, even while the old desktop's applications
  and their child processes are still shutting down.
- Stopping the controller ends every private desktop. If the controller
  exits without ending them, a separate supervisor for each desktop stops
  its processes and removes its runtime directory, the home directory
  launched applications used included.
- Each desktop has one driver at a time
  ([The driving lease](#the-driving-lease)). Pointer and keyboard input, a
  paste's chord included, land on that desktop's foreground. The clipboard
  belongs to the whole desktop, and any program there can read it. A clipboard
  action is still refused with `focus_changed` where the focused window is not
  the one its observation recorded. Window and workspace operations can target an unfocused
  window by its ID. An accessibility action reaches only an element of the
  window that had focus in the observation its batch cites, or of the
  window that observation named in `accessibility_window`, which
  [needs no focus](#reading-a-window-beside-the-focused-one). A handle from
  another window is refused with `stale_accessibility_target` before
  dispatch. Observe with that window named to act on it. Pointer or keyboard
  input to an application in the background and an independent seat on
  the live desktop are not supported.
- Niri is the only supported compositor.
- Waldo is a development tool for your own machine, not for a shared
  workstation.
