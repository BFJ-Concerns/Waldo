# Asking the operator's permission

`SKILL.md` says what needs the operator's permission and has you look up what
stands with `{}`. Read this when what you need stands at `ask`.

## A yes you already have

- **The operator's own request, for the live desktop.** One that asks for
  the work to be done on their desktop, or in something they have open
  there, is a yes for this once, and so is a standing instruction of theirs
  that allows it. Record `once`.
- **The operator's own request, for what it names of their accounts.** One
  that itself tells you to use a password, profile or login of theirs, or to
  sign in as them, is a yes for that use, for this once: "sign in to the
  wiki with my saved password", say, or "use my own browser profile", which
  brings whatever that profile is already signed in to. Go ahead without
  asking, and record nothing: a recorded `once` would stretch the yes to all
  their accounts for the rest of the session. The tool therefore still
  answers `ask` for `accounts`, and Waldo refuses nothing over it. Any other
  password, profile, login or sign-in still needs a yes, and a task that
  merely turns out to need a login has not given one.
- **A `once` that has been forgotten.** Waldo holds `once` in the memory of
  its MCP server, so a server that restarts answers `ask` again. Where the
  tool answered `once` earlier in this conversation, and the operator has
  not taken it back, record `once` again without asking.

An `always` is kept on disk and survives a restart. Where the tool answered
`always` earlier and answers `ask` now, the operator has taken it back from
outside this conversation: ask again.

## The question

Ask in your own conversation with the operator, once, for everything the
task still needs: where it needs both their live desktop and their accounts,
one question covers both. They need to know:

- what you want it for, and what Waldo reported where that is the reason;
- that for the live desktop the yes is for the whole of it, everything open
  there included;
- that they can say yes for this once or always, and that always covers
  every agent using Waldo on this computer;
- that they can take it back: by telling you, or, for an always, with
  `waldo permission` in a shell as well.

A yes for the live desktop lets you use an application they are already
signed in to there. Having a password manager fill in a login, or signing in
to anything new, is a use of their accounts, there too.

## Recording the answer

Call `permission` with what the operator said, and only that. A field you
leave out keeps the answer it has.

- Yes for this once, or a yes that does not say how long:
  `{"live_desktop":"once"}`.
- Yes always: `{"accounts":"always"}`.
- Different answers to one question:
  `{"live_desktop":"always","accounts":"once"}`.
- No: record nothing, since `ask` already stands. Do not put the question
  again unless the operator reopens it.
- A yes taken back: stop what you are doing with it, then record `ask`, as
  in `{"live_desktop":"ask"}`. Where it was for their live desktop, call
  Stop, which is never refused, and shut down what you launched there by its
  process.

A result marked as an error carries a `limitation`: Waldo could not keep an
answer, take one back or read what stands. The two answers in the result are
what holds, and an `always` that could not be kept holds as `once`. Tell the
operator what the limitation says. Where a yes could not be taken back, the
result still shows it, and you act on what the operator said.
