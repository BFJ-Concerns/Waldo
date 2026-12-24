# Asking the operator's permission

`SKILL.md` says what is the operator's to allow and how Waldo has their app
ask them for it. This file says when you already have a yes and when one is
over, when the `waldo` command needs one, what each answer asks of you, how to
ask where the app cannot, and what to record.

## A yes you already have

- **The operator's own request, for the live desktop.** One that asks for
  the work to be done on their desktop, or in something they have open
  there, is a yes for this once, and so is a standing instruction of theirs
  that allows it. Record `once` before your first request there, or their
  app asks them for what they have already said.
- **A yes to one of their accounts.** Where their request itself tells you to
  use a password, profile or login of theirs, or to sign in as them, or they
  say yes in the conversation to one you named, that is a yes for that use,
  for this once: "sign in to the wiki with my saved password", say, or "use
  my own browser profile", which brings whatever that profile is already
  signed in to. Go ahead without calling `permission`: a recorded `once`
  would stretch the yes to all their accounts, and `needed` would ask them
  for all of those. Any other password, profile, login or sign-in still
  needs a yes, and a task that merely turns out to need a login has not given
  one.

A yes for the live desktop lets you use an application they are already
signed in to there. Having a password manager fill in a login, or signing in
to anything new, is a use of their accounts, there too.

## A yes that is over

A yes that stood earlier in this conversation, and reads `ask` now without
your having recorded that, has ended:

- **A `once`** is held in the memory of Waldo's MCP server and ends with it.
  Many apps keep that server until the operator quits them, so a `once` can
  outlast this session, but not the app: they were told that it ends when they
  quit. The server may instead have restarted while the app ran on. You cannot
  tell which, so take it as over either way.
- **An `always`** is kept on disk and survives a restart, so the operator has
  taken it back from outside this conversation.

Where the task still needs that yes, have them asked again in the usual way.
Do not record it again yourself, nor a request or standing instruction of
theirs from before it ended, whose yes went with it. A new request of theirs
that itself puts the work on their live desktop is a new yes, to record as
above. Being told to carry on, as in a conversation they resume, is not one.

## The `waldo` command

The `waldo` command-line client is the operator's own tool, so it asks nobody
and refuses nothing. Run on the live desktop, as in
`waldo --desktop live query`, or with an `observe`, `act`, `screenshot` or
`send` that reaches that desktop, it needs the same yes as a tool call. Get it
as for a program you launch there, by calling `permission` with
`{"needed":["live_desktop"]}` first. On your own private desktop the command
needs none, `waldo launch` included.

## What came of the question

A call of `permission` with `needed` says in `outcome` what came of it. A
request about the live desktop is served on a yes, and otherwise refused with
`permission_needed`, whose message says which of the others it was.

- `permitted`: a yes stands for all you named. Go ahead, with no need to
  mention it.
- `declined`: the operator said no, now or earlier. Waldo does not put the
  question again until something new is recorded, so do not ask in the
  conversation either. If they reopen it themselves, as by a later request
  that puts the work on their desktop, record what they say.
- `dismissed`: the question was closed without an answer, as happens with
  nobody there. Where a request of theirs had already given you a yes, as
  above, that you never recorded and that is not over, act on that one.
  Otherwise do as after a no: sending the same thing again would put the
  question again, so do that only if they bring it up.
- `ask_in_conversation`: the app cannot put the question. Ask there yourself,
  as below.

The result's `live_desktop` and `accounts` say what stands for each: `once`
or `always` for a yes, `ask` for none, and `declined` where the operator said
no to that one when Waldo asked. One can be allowed where the other is not.
`declined` is only ever reported: recording `ask`, `once` or `always` clears
it.

## Asking in the conversation

Only where the app cannot put the question, ask in your own conversation with
the operator, once, for everything the task still needs that reads `ask`.
Leave alone what reads `declined`. Where the task needs both their live
desktop and their accounts, one question covers both. They need to know:

- what you want it for, and what Waldo reported where that is the reason;
- for the live desktop, that the yes is for the whole of it, everything open
  there included;
- for their accounts, whether you mean one password, profile or login, which
  you name, or all of them. Ask for the one where that is all the task
  needs. A yes to it is for it alone and is not recorded;
- that they can say yes for this once or always, and that always covers
  every agent using Waldo on this computer. Waldo keeps no always for a
  single login, so offer it only for their live desktop or for all their
  accounts;
- that they can take it back: by telling you, or, for an always, with
  `waldo permission` in a shell as well.

Record a yes to their live desktop or to all their accounts. Then send the
refused request again or go on with what you needed it for. After a no, or
with nobody to answer, do as after a `declined`.

## Recording what the operator says

An answer they give in the app is recorded for you. Record what they say in
the conversation, whichever way they were asked, and only that. Some apps'
question offers no always and has them tell you instead. A field you leave
out keeps the answer it has. `accounts` always means all their saved
passwords and accounts, so record it only for a yes that was plainly to all
of them: where you asked, your question said so.

- Yes for this once, or a yes that does not say how long:
  `{"live_desktop":"once"}`.
- Yes always: `{"accounts":"always"}`.
- Different answers to one question:
  `{"live_desktop":"always","accounts":"once"}`.
- An answer for one, where the task needs the other as well:
  `{"live_desktop":"always","needed":["accounts"]}`. The answer is recorded
  before anything is asked.
- No: record nothing, and do not put the question again unless the operator
  reopens it.
- A yes taken back: stop what you are doing with it, then record `ask`, as
  in `{"live_desktop":"ask"}`. Where it was for their live desktop, call
  Stop, which is never refused, and shut down what you launched there by its
  process. Telling you to stop takes a yes back too: Waldo's question
  promises them so, and nothing ends the yes but your recording it.

`{}` records nothing and asks nobody: it reports what stands.

A result marked as an error carries a `limitation`: Waldo could not keep an
answer, take one back or read what stands. The two answers in the result are
what holds, an `always` that could not be kept holds as `once`, and an
`outcome` beside them still counts. A request served on an always given in
the app that could not be kept says so in `permission_limitation`, and is no
error. Tell the operator what either says. Where a yes could not be taken
back, the result still shows it, and you act on what the operator said.
