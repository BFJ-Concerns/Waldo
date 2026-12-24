# When your private desktop cannot serve the task

This file says what the refusal of a private desktop means, what to turn to
in its place, and what to check on the live desktop before you work there.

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

Where only the live desktop is left, tell the operator in the conversation
what Waldo reported, that you are turning to theirs for the task, and that a
yes covers everything open there, because the question their app puts to them
may say none of it. Then send your request there without waiting for a reply:
the app asks them if no yes stands. A request or a standing instruction of
theirs that allows the live desktop where a private one cannot do the work is
already a yes, which you record first, as `references/asking-permission.md`
describes.

## A program that needs X11

The live desktop may lack X11 as well, because X11 on either desktop rests on
the same programs on the machine, and you cannot look without permission: a
Query of the live desktop needs it too. So say as well, before you send
anything there, that the program may turn out not to run there either.

Then Query the live desktop before you do anything else there,
`{"include_windows":false,"desktop":{"type":"live"}}`, and read
`capabilities.x11`. Refused `permission_needed`, do as its message says. With
`available` true, go on. With `available` false, or where the Query fails for
another reason, nothing shows the program would run: tell the operator
what Waldo reported of each desktop, and do nothing more on theirs, because
working there would cost them their desktop for a program that exits at
start.
