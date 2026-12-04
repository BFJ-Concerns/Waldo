# When your private desktop cannot serve the task

`SKILL.md` gives the rule: the task moves to the live desktop only on the
operator's word. This file says what the refusal of a private desktop
means, what to check before the live desktop is offered, what to tell the
operator, and what counts as their word.

Not every installation can run a private desktop: where this one cannot, a
request naming `private` is refused with what is missing, and
`capabilities.private_desktop` in a Query of the live desktop reports the
same; that Query only reads, and disturbs nothing of the operator's. And on
an installation that can run one, a desktop can still fail while it is
starting, which the capability does not show.
`references/launched-applications.md` says how a private desktop that is
running comes to lack X11, or the operator's settings and logins.

The live desktop is not offered for work that nothing has shown it can do.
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
