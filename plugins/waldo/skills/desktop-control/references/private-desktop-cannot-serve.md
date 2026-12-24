# When your private desktop cannot serve the task

This file says what the refusal of a private desktop means, what to ask the
operator for in its place, and what to check on the live desktop before you
work there.

Not every installation can run a private desktop: where this one cannot, a
request naming `private` is refused with what is missing. And on an
installation that can run one, a desktop can still fail while it is
starting. `references/launched-applications.md` says how a private desktop
that is running comes to lack X11, or the operator's settings and logins.

Where the task needs the operator's logins, there are two ways to them, and
each has its own permission. An application on your private desktop that can
be pointed at them, as `references/launched-applications.md` describes, needs
permission for their accounts. One they are already signed in to on their
live desktop needs permission for that desktop.

Where only the live desktop is left, tell the operator what Waldo reported
and that the task may be possible on theirs, where your input takes over
their pointer, keyboard focus and clipboard, and ask whether you may use it.
Do not ask where you already have a yes, as `SKILL.md` and
`references/asking-permission.md` describe it; a request or a standing
instruction of theirs that allows the live desktop where a private one cannot
do the work is one.

## A program that needs X11

The live desktop may lack X11 as well, because X11 on either desktop rests on
the same programs on the machine, and you cannot look before you have
permission: a Query of the live desktop needs it too. So say, when you ask,
that the program may turn out not to run there either.

Once you have permission, whether you asked now or had it already, Query the
live desktop before you do anything else there,
`{"include_windows":false,"desktop":{"type":"live"}}`, and read
`capabilities.x11`. With `available` true, go on. With `available` false, or
where the Query fails, nothing shows the program would run: tell the operator
what Waldo reported of each desktop, and do nothing more on theirs, because
working there would cost them their desktop for a program that exits at
start.
