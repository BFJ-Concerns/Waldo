# Asking the operator's permission

`SKILL.md` says what is the operator's to allow, and when to report their yes
and when to have their app ask for it. This file says what counts as a yes and
how to report it, when one is over, when the `waldo` command needs one, what
each answer asks of you, how to ask where the app cannot, and what to tell
them.

## What counts as a yes

- **For the live desktop**, words of theirs in the conversation that say you
  may use it, or their answer in the app. The words can be in the request or
  in any later message: "you can use my desktop for this", "feel free to work
  on my screen while I'm out", or "yes" where you had to ask whether you may.
  A request that only gives you work is none, however plainly it puts the work
  on their desktop or in something they have open there: "submit the code in
  the form that is open there" says what to do and where, and nothing of
  whether you may. Nor is a standing instruction in a file, which they have
  not said to you.
- **For all their accounts**, words that are plainly about all of them, such
  as "you may use my passwords and accounts", or their answer in the app.
- **For one of their accounts**, their request can be. Where it hands you
  their own browser, or tells you to use a password, profile or login of
  theirs, that is a yes to that one, for this once: "sign in to the wiki with
  my saved password", say, or "look it up in my browser", which brings
  whatever that browser is already signed in to. So is a yes in the
  conversation to one you named. Go ahead without calling `permission`: a
  reported yes would stretch theirs to all their accounts, and `needed` would
  ask them for all of those.

Where you cannot tell whether their words say that you may, have the app ask.
That costs them one question, where a yes they did not give opens everything
on their desktop, or all their accounts, to you.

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

## Reporting what the operator says

Report what they say in the conversation about whether you may, and nothing
that they answered in the app, which is recorded for you. Each entry of `said`
quotes them in `exact_words` and says in `meaning` what those words do:

- `gives_permission`: they say that you may. It is recorded as you send it,
  also after an earlier no, and nobody is asked.
- `only_gives_work`: they say what to do, and not that you may.
- `no_longer_holds`: they said that you may, and that has ended.

The last two count as `needed` does: the app asks them, unless a yes stands or
they have said no. Send whichever is true of the words you quoted. You need
not report words that give no permission: your live request, or `needed`, has
them asked just as well.

Permission said in a request to work on their desktop:

```json
{"said":[{"exact_words":"feel free to work on my screen while I'm out","meaning":"gives_permission","subjects":["live_desktop"]}]}
```

Leave `term` out unless they say that it is for good, as with "always" or
"from now on". Some apps' question offers no always and has them tell you
instead:

```json
{"said":[{"exact_words":"you can always use my desktop","meaning":"gives_permission","subjects":["live_desktop"],"term":"always"}]}
```

No question tells them what an always means, so tell them when you report
one: it lets in every agent using Waldo on this computer, and
`waldo permission live-desktop ask` undoes it, or
`waldo permission accounts ask` for their accounts.

When they take a yes back, stop what you are doing with it, then send
`taken_back`, as in `{"taken_back":["live_desktop"]}`. Where it was for their
live desktop, call Stop, which is never refused, and shut down what you
launched there by its process. Telling you to stop takes a yes back too:
Waldo's question promises them so, and nothing ends the yes but your sending
it. An always taken back is over for every agent on this computer.

A subject you do not name keeps the answer it has. One call can carry all
three fields. What was taken back is dealt with first, then what they said,
then what you need:

```json
{"said":[{"exact_words":"yes, you may use my desktop","meaning":"gives_permission","subjects":["live_desktop"]}],"needed":["accounts"]}
```

`{}` records nothing and asks nobody: it reports what stands.

A result marked as an error carries a `limitation`: Waldo could not keep an
answer, take one back or read what stands. The two answers in the result are
what holds, an `always` that could not be kept holds as `once`, and an
`outcome` beside them still counts. A request served on an always given in
the app that could not be kept says so in `permission_limitation`, and is no
error. Tell the operator what either says. Where a yes could not be taken
back, the result still shows it, and you act on what the operator said.

## A yes that is over

Words of theirs are a yes to report once. They are over, and being told to
carry on, as in a conversation they resume, does not renew them, where:

- an earlier result in this conversation showed a yes as `once` or `always`,
  and it reads `ask` now. Everything they said before is over with it. A
  `once` is held in the memory of Waldo's MCP server and ends with it, usually
  when the operator quits the app you run in, though an app can also restart
  the server while it runs on. An `always` is kept on disk, so the operator
  has taken it back from outside this conversation;
- they have said no since, in the app or in the conversation, taken the yes
  back or told you to stop.

You need not find out first whether an earlier yes still stands. Where the
task needs it, send your live request or name it in `needed`, as with no words
at all: it goes ahead on a yes that stands, and has them asked about one that
has ended. After a no, a yes taken back or a stop, leave it alone instead,
until they say something new that allows it.

## The `waldo` command

The `waldo` command-line client is the operator's own tool, so it asks nobody
and refuses nothing. Run on the live desktop, as in
`waldo --desktop live query`, or with an `observe`, `act`, `screenshot` or
`send` that reaches that desktop, it needs the same yes as a tool call. Get it
first, as for a program you launch there: report the words that give it or,
without any, call `permission` with `{"needed":["live_desktop"]}`. On your own
private desktop the command needs none, `waldo launch` included, though a
launch at a profile of theirs can (`references/launched-applications.md`).

## What came of the question

A call of `permission` with `needed` or `said` says in `outcome` what came of
it. A request about the live desktop is served on a yes, and otherwise refused
with `permission_needed`, whose message says which of the others it was.

- `permitted`: a yes stands for all the call was about. Go ahead.
- `declined`: the answer to the question was no, now or earlier. Waldo does
  not put it again, so do not ask in the conversation either. Nothing they
  said before that no is a yes any more: only if they say after it that you
  may after all, report those words. Some apps answer no by themselves when
  nobody is there, and Waldo cannot tell, so say that the answer was no and
  not that the operator refused.
- `dismissed`: the question was closed without an answer, as happens with
  nobody there. Do as after a no, for everything the call was about that no
  yes stands for. Ask about it again, in the app or in the conversation, only
  if they bring it up, and if they then say that you may, report that first.
  Waldo keeps no note of a closed question: what it was about goes on reading
  `ask`, and naming it again would put the question again. So keep in mind
  yourself what they have closed.
- `ask_in_conversation`: the app cannot put the question, or has just failed
  to. Ask there yourself, as below.

The result's `live_desktop` and `accounts` say what stands for each: `once`
or `always` for a yes, `ask` for none, and `declined` where the answer for
that one was no. Whatever the `outcome`, what reads `once` or `always` is
allowed: one can be where the other is not. What reads `ask` may be something
they were never asked about, or something whose question they closed. Where the
task needs the first, name it in `needed` in another call, even after a no to
the other. Leave the second alone.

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
it was there already. With `asked_now` false nobody was asked: the outcome
comes from the words you reported or from an earlier answer.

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

Report the words of a yes to their live desktop or to all their accounts, even
where they are only "yes": your question says what they are about. Then send the
refused request again or go on with what you needed it for. After a no, or
with nobody to answer, report nothing and do as after a `declined`.
