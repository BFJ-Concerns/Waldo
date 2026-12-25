# Asking the operator's permission

`SKILL.md` says what is the operator's to allow and how Waldo has their app
ask them for it. This file says what counts as a yes and when one is over,
when the `waldo` command needs one, what each answer asks of you, how to ask
where the app cannot, and what to report.

## What counts as a yes

- **For the live desktop**, only their answer to the question, in the app or,
  where the app cannot ask, in the conversation. No request of theirs is one,
  however plainly it puts the work on their desktop or in something they have
  open there, nor is a standing instruction. Send your request, and they are
  asked if no yes stands.
- **For one of their accounts**, their request can be. Where it hands you
  their own browser, or tells you to use a password, profile or login of
  theirs, that is a yes to that one, for this once: "sign in to the wiki with
  my saved password", say, or "look it up in my browser", which brings
  whatever that browser is already signed in to. So is a yes in the
  conversation to one you named. Go ahead without calling `permission`: a
  reported `once` would stretch the yes to all their accounts, and `needed`
  would ask them for all of those.

Any browser, password, profile or login that they did not hand you still needs
a yes. A request that only mentions a login has not given one: "find out why
my wiki login stopped working" does not say to sign in with it. Nor has a task
that merely turns out to need a login. A yes for the live desktop lets you use
an application they are already signed in to there. Having a password manager
fill in a login, or signing in to anything new, is a use of their accounts,
there and in a browser they handed you too.

A browser they handed you may be running on their live desktop, which needs
the yes for that desktop as well. `references/launched-applications.md` says
how to tell before you launch it.

## A yes that is over

A yes that stood earlier in this conversation, and reads `ask` now without
your having sent that, has ended. A `once` is held in the memory of Waldo's
MCP server and ends with it, usually when the operator quits the app you run
in, though an app can also restart the server while it runs on. An `always` is
kept on disk, so the operator has taken it back from outside this
conversation.

Do not report that yes again. Being told to carry on, as in a conversation
they resume, does not renew it. Where the task still needs it, have them asked
again in the usual way.

## The `waldo` command

The `waldo` command-line client is the operator's own tool, so it asks nobody
and refuses nothing. Run on the live desktop, as in
`waldo --desktop live query`, or with an `observe`, `act`, `screenshot` or
`send` that reaches that desktop, it needs the same yes as a tool call. Get it
as for a program you launch there, by calling `permission` with
`{"needed":["live_desktop"]}` first. On your own private desktop the command
needs none, `waldo launch` included, though a launch at a profile of theirs can
(`references/launched-applications.md`).

## What came of the question

A call of `permission` that has them asked, with `needed` or with a yes you
report, says in `outcome` what came of it. A request about the live desktop is
served on a yes, and otherwise refused with `permission_needed`, whose message
says which of the others it was.

- `permitted`: a yes stands for all the call was about. Go ahead.
- `declined`: the answer to the question was no, now or earlier. Waldo does
  not put it again until you report a yes, so do not ask in the conversation
  either. Some apps answer no by themselves when nobody is there, and Waldo
  cannot tell, so say that the answer was no and not that the operator
  refused.
- `dismissed`: the question was closed without an answer, as happens with
  nobody there. Do as after a no, for everything the call was about that no
  yes stands for. Ask about it again, in the app or in the conversation, only
  if they bring it up. Waldo keeps no note of a closed question: what it was
  about goes on reading `ask`, and naming it again would put the question
  again. So keep in mind yourself what they have closed.
- `ask_in_conversation`: the app cannot put the question, or has just failed
  to. Ask there yourself, as below. Where you were reporting what they had
  already told you there, send that again instead: it is now recorded.

The result's `live_desktop` and `accounts` say what stands for each: `once`
or `always` for a yes, `ask` for none, and `declined` where the answer for
that one was no. Whatever the `outcome`, what reads `once` or `always` is
allowed: one can be where the other is not, and a no to always leaves standing
a `once` they gave before. What reads `ask` may be something they were never
asked about, or something whose question they closed. Where the task needs the
first, name it in `needed` in another call, even after a no to the other.
Leave the second alone.

After a no or no answer, leave alone what is not allowed and do what you can
without it. End with a message to the operator that says what you could not do
and why, and does not leave the work sounding as if it were still going on.
Where the work was to run with nobody there, you may add that they can allow
the desktop before the next such run with
`waldo permission live-desktop always`, which lets in every agent on this
computer until they take it back. That command is theirs to run, never yours.

## What to tell them about it

`asked_now` in a `permission` result, or `permission_asked_now` in that of a
query, observe or act, is true where the question was put during that call. A
yes is then one they have just given, `always` included: never tell them that
it was there already. With `asked_now` false the outcome comes from what they
said before.

A `once` lasts until they quit the app you run in, or tell you to stop. Call
that app by its name, such as Claude Code or the Codex CLI. Waldo runs inside
it, so there is no Waldo app for them to quit.

## Asking in the conversation

Only where the app cannot put the question, ask in your own conversation with
the operator, once, for everything the task still needs that reads `ask`.
Leave alone what reads `declined`, and what a question they closed was about.
Where you are to ask for both their live desktop and their accounts, one
question covers both. They need to know:

- what you want it for, and what Waldo reported where that is the reason;
- for the live desktop, that the yes is for the whole of it, everything open
  there included;
- for their accounts, whether you mean one password, profile or login, which
  you name, or all of them. Ask for the one where that is all the task
  needs. A yes to it is for it alone and is not reported;
- that they can say yes for this once or always, and that always covers
  every agent using Waldo on this computer. Waldo keeps no always for a
  single login, so offer it only for their live desktop or for all their
  accounts;
- that they can take it back: by telling you, or, for an always, with
  `waldo permission` in a shell as well.

Report a yes to their live desktop or to all their accounts. Then send the
refused request again or go on with what you needed it for. After a no, or
with nobody to answer, report nothing and do as after a `declined`.

## Reporting what the operator says

An answer they give in the app is recorded for you. Report to `permission`
only what they have said in the conversation about permission itself, never
what you take a request to mean:

- their yes, where you had to ask there: `{"live_desktop":"once"}`, also for
  one that does not say how long;
- always, whenever they say it: `{"accounts":"always"}`. Some apps' question
  offers no always and has them tell you instead;
- that you may after all, after a no: `once`, or `always` if they say so;
- a yes taken back: stop what you are doing with it, then send `ask`, as in
  `{"live_desktop":"ask"}`. Where it was for their live desktop, call Stop,
  which is never refused, and shut down what you launched there by its
  process. Telling you to stop takes a yes back too: Waldo's question
  promises them so, and nothing ends the yes but your sending it.

Where the app can ask, a yes you report has it ask them to confirm, unless
such a yes stands already, so go by the `outcome`. For `always` that question
says that it is for good and for every agent. Where the app cannot ask, your
report is recorded as you send it. An `ask` counts at once in every app.

`accounts` always means all their saved passwords and accounts, so report it
only for a yes that was plainly to all of them: where you asked, your question
said so. A field you leave out keeps the answer it has. Answers and `needed`
can go in one call, as in `{"live_desktop":"always","needed":["accounts"]}`,
and the answers are dealt with first. `{}` records nothing and asks nobody: it
reports what stands.

A result marked as an error carries a `limitation`: Waldo could not keep an
answer, take one back or read what stands. The two answers in the result are
what holds, an `always` that could not be kept holds as `once`, and an
`outcome` beside them still counts. A request served on an always given in
the app that could not be kept says so in `permission_limitation`, and is no
error. Tell the operator what either says. Where a yes could not be taken
back, the result still shows it, and you act on what the operator said.
