# When your private desktop cannot serve the task

A request naming `private` can fail, and its error says why. Not every
installation can run a private desktop: where this one cannot, the request
is refused with what is missing, and `capabilities.private_desktop` in a
Query of the live desktop reports the same; that Query only reads, and
disturbs nothing of the operator's. And on an installation that can run
one, a desktop can still fail while it is starting, which the capability
does not show.

A private desktop that is running can still lack something the task needs,
as `references/launched-applications.md` explains: one that does not serve
X11 cannot run a program that has no Wayland support, and an application
launched into one has none of the operator's settings or logins.

In each of these cases the task does not move to the live desktop on your own
decision: acting there takes over the operator's screen, pointer, keyboard
focus and clipboard, perhaps while they are using them, so whether the task
is worth that is theirs to say.

Nor is the live desktop offered for work that nothing has shown it can do.
It has capabilities of its own, and what your private desktop lacks it may
lack as well: X11 on either desktop rests on the same programs on the
machine. So where the task needs a program with no Wayland support, Query
the live desktop, `{"include_windows":false,"desktop":{"type":"live"}}`,
and read `capabilities.x11` in the result before you offer the live
desktop, and before you move there on authority the operator gave in
advance. That Query only reads, so it needs no authority from them. With
`available` false, or where the Query fails, nothing shows the program
would run there: tell the operator what Waldo reported of each desktop, and
leave the live desktop unoffered and unused, because moving there would
cost them their desktop for a program that exits at start.

Where the live desktop's `capabilities.x11` is available, or the task does
not depend on X11, tell the operator what Waldo reported and
that the task can be done on their live desktop if they want it there, and
work there once they say so. They have already said so when their request,
or a standing instruction of theirs, put the work on their own desktop or
allowed the live desktop where a private one cannot do the work.
