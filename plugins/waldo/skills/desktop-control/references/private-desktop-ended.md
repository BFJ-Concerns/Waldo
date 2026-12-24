# When your private desktop ends

A private desktop ends when its compositor stops, when the operator ends it,
or when Waldo does after a long time unused. You find out in one of two ways:

- **A refusal.** A request naming the desktop by its `desktop_id` answers
  `unknown_desktop`, or one sent just as the compositor stops fails with a
  retryable `backend_failure`: repeat that one.
- **A stale Act.** An Act names no desktop, so it fails as ordinary
  staleness does, with `stale_observation`; when the Observe you send next
  answers `unknown_desktop`, the desktop has ended rather than changed.

From the moment the desktop stops, or Waldo begins closing it, Query's
`desktops` no longer lists it either.

Start a new private desktop with a Query naming `private`, the one time
`private` is sent again, and keep the new `desktop_id` to name the new desktop
by. That Query can itself be refused for a short while. Waldo looks for
stopped desktops about every half minute and begins closing each one it
finds, and until it has begun closing yours, `private` may fail with
`unknown_desktop`, marked retryable, saying that your private desktop has
ended. Repeat the Query every several seconds. The refusal stops as soon as
the closing has begun, so it seldom lasts longer than that half minute, and a
closing that is slow to finish does not prolong it. A refusal that has lasted
a couple of minutes means the closing has not begun: tell the operator what
Waldo reported. They can begin it from their shell with
`waldo end-desktop <desktop_id>`. That command answers `unknown_desktop` for a
desktop whose closing has already begun, by Waldo's own check or by an
earlier command, so that answer means the desktop has ended, not that ending
it failed: repeat your Query.

The new desktop is empty, and nothing carries over. The applications, windows
and unsaved input of the old desktop are gone, with every file saved under
its home (`references/launched-applications.md`), and its observations and
identifiers mean nothing on the new one. Waldo ends every process launched in
a desktop it closes, so drop those processes from your launch record and do
not signal them, now or at clean-up: a process identifier you recorded may by
then belong to another program. The files and directories you recorded are
still yours to delete. Launch the applications again with the new
`desktop_id`, and redo the work that existed only in the old desktop.

Because the new desktop can answer before Waldo has finished ending the old
one's processes, one of them may for a short while still hold something that
lies outside the desktop, such as a network port or a lock on a file. Waldo
is ending it. If an application you launch again fails on something the old
one held, wait several seconds and launch it again.

One kind of step is not simply redone: the act `SKILL.md` says is not sent
again on a guess, one that was in flight when the desktop ended, so that
nothing reached you showing whether it took effect. Look first for evidence
the desktop's end did not destroy: a file, the application's own record
once it is open again, a confirmation the service sent. Where that settles
it, go on from what it shows. Where it does not, leave the act unrepeated, tell the
operator what you sent and that you cannot tell whether it took effect, ask
whether to send it again, and wait for their answer; telling them and going
straight on is not asking. The exception is a request of theirs that
already says what to do when an outcome cannot be known.
